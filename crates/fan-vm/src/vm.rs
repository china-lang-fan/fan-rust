//! 栈式虚拟机的取指-译码-执行循环。
//!
//! 值统一使用 fan-object 的 [`Object`]；全局绑定与原生内建通过 [`Runtime`]
//! 访问，VM 不重复实现宿主能力。函数帧承载局部槽位，模块全局名落到 VM 自己的
//! 全局表（后续与模块导出统一）。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use fan_code::chunk::{Chunk, MixfixChunk, ModuleChunk};
use fan_code::opcode::Opcode;
use fan_object::{Builtin, HandleKind, HandleValue, Object, Runtime, TagContextValue};

use crate::error::{VmError, VmResult};

/// 函数调用帧最大嵌套深度。`enter_call_frame` 建帧前检查当前帧深度，
/// 超过上限即报 VM 错误而不是栈溢出 abort。
/// 与 tree 引擎的 MAX_CALL_DEPTH 保持一致。
pub const MAX_FRAME_DEPTH: usize = 40;
use crate::frame::Frame;
use crate::loader::ModuleLoader;
use crate::scheduler::{Fiber, FiberState, Scheduler, WaitCause};
use crate::upvalue::{Closure, ModuleId, Upvalue};
use crate::value::const_to_object;
use crate::vm_function::{SharedRegistry, VmFunctionRegistry};

/// 主模块在模块表中的固定标识。
pub const MAIN_MODULE: ModuleId = 0;

/// 协程让出控制信号的哨兵错误。
///
/// 管道暂不可收发、`等待` 的任务未完成、阻塞 `选择` 无就绪分支时，操作码处理
/// 返回该哨兵；它沿 `execute_steps` 的 `?` 冒泡到 fiber 驱动边界（而非 Rust 调用
/// 栈语义上的失败），调度器据此保存当前 fiber 执行态并切换到下一个就绪 fiber。
/// 与 [`THROW_SENTINEL`]（凡语 `崩溃了`）区分：yield 是正常调度，throw 是错误传播。
pub const YIELD_SENTINEL: &str = "__vm_yield__";

/// fiber 入口帧正常 `返回` 的结束哨兵。
///
/// 派生 fiber 的最底帧是函数帧（以 `返回` 而非 `Halt` 终结）。当它返回到帧深度 0
/// 时，[`Vm::handle_frame_return`] 透出本哨兵，事件循环据此把该 fiber 标记为 Done
/// 并记录返回值；与 yield（继续调度）和 throw（错误传播）区分。
pub const FIBER_DONE_SENTINEL: &str = "__vm_fiber_done__";

/// 主模块 fiber 在资源表中的固定句柄 id。
///
/// 统一 fiber 模型：主模块执行也建模为一个常驻 fiber，其执行态在切入首个派生
/// fiber 时换出存于此资源位，所有协程跑完后换回。线程内句柄 id 从 1 单调递增，
/// 0 永不被 `HandleValue::new` 分配，故可安全用作主 fiber 键。
pub const MAIN_FIBER_ID: u64 = 0;

/// 分段函数分派目标。
///
/// `module_id` + `fn_index` 是链接期即可确定的静态定位（保留它使尚未执行到
/// MakeClosure 的同模块前置引用也能解析）；`closure` 在模块入口执行到该分段
/// 函数的 MakeClosure 时补登，携带已从模块入口帧捕获的持久 upvalue 句柄。
/// 跨模块调用时被导入模块的入口帧已弹出，只有带上 closure 才能正确解析函数体
/// 里对兄弟顶层名的引用，故调用期优先使用 closure，缺失时回退静态定位。
#[derive(Clone)]
pub struct MixfixTarget {
    pub module_id: ModuleId,
    pub fn_index: u16,
    pub closure: Option<Rc<Closure>>,
}

/// 栈展开哨兵消息：`崩溃了` 触发的控制流用它与真实 VM 错误区分，
/// 沿调用帧上溯时每帧先执行自己的 `稍后` 队列。
const THROW_SENTINEL: &str = "__vm_throw__";

/// 跨 VM 共享的模块表：模块 ID → 模块块（持有所有权）。
pub type SharedModules = Rc<RefCell<HashMap<ModuleId, Rc<ModuleChunk>>>>;

/// 跨 VM 共享的分段函数分派表：(根段名, 运行时签名) → 分派目标。
/// 主/子 VM 共享同一张表，使跨模块的分段函数调用也能正确做重载分派。
pub type SharedMixfixRegistry = Rc<RefCell<HashMap<(String, String), MixfixTarget>>>;

/// 扩展方法（含模型方法）分派目标。
///
/// `module_id` + `fn_index` 是链接期即可确定的静态定位（同模块前置引用、入口帧
/// 仍在栈上时据此回退按帧解析 upvalue）；`closure` 在模块入口执行到该扩展方法的
/// MakeClosure 时补登，携带已从模块入口帧捕获的持久 upvalue 句柄。跨模块调用时
/// 被导入模块的入口帧已弹出，只有带上 closure 才能解析方法体里对兄弟顶层名的引用。
#[derive(Clone)]
pub struct MethodTarget {
    pub module_id: ModuleId,
    pub fn_index: u16,
    pub closure: Option<Rc<Closure>>,
}

/// 跨 VM 共享的方法分派表集合。
///
/// 三张表原先为 VM 实例私有，子 VM（加载被导入模块）链接的扩展方法主 VM 查不到，
/// 跨模块成员访问会误报「不支持成员访问」。改为与分段函数表同构的共享结构后，
/// 主/子 VM 经同一组表解析模型方法、基本类型扩展方法与命名类型扩展方法。
#[derive(Default)]
pub struct MethodTables {
    /// 模型（class）方法表：(类名, 方法名) → 目标。
    pub method: HashMap<(String, String), MethodTarget>,
    /// 基本类型扩展方法表：(运行时类型标识, 方法名) → 目标。
    pub primitive: HashMap<(String, String), MethodTarget>,
    /// 自定义命名类型扩展方法表：(命名类型名, 方法名) → 目标。
    pub named: HashMap<(String, String), MethodTarget>,
}

/// 可共享的方法表句柄。
pub type SharedMethodTables = Rc<RefCell<MethodTables>>;

/// 已导入模块成员在当前 VM 的裸名回退绑定。
///
/// 多模块导出同名成员时来源累积到 ≥2 即歧义：裸用报错并提示限定访问，
/// 但 `模块.成员` 与 `通过` 仍可用。
#[derive(Debug, Clone)]
struct ImportedEntry {
    /// 唯一来源时的值；歧义时保留首个值备查（不直接用于解析）。
    value: Object,
    /// 提供该名字的模块别名列表。
    sources: Vec<String>,
}

impl ImportedEntry {
    fn is_ambiguous(&self) -> bool {
        self.sources.len() >= 2
    }
}

/// 单线程栈式虚拟机。
pub struct Vm<'m> {
    /// 已链接的模块表，主模块固定为 [`MAIN_MODULE`]；主/子 VM 与加载器共享。
    modules: SharedModules,
    /// 当前执行的模块 ID（帧自身也记录所属模块，这里仅为入口运行提供默认值）。
    current_module: ModuleId,
    runtime: Rc<RefCell<Runtime>>,
    frames: Vec<Frame>,
    stack: Vec<Object>,
    /// 展开 `...` 的边界标记：记录压入标记时刻的值栈长度，供 Marked 系列指令结算。
    marks: Vec<usize>,
    /// 每帧独立的局部槽位区，按帧槽位基址切片。
    slots: Vec<Object>,
    globals: HashMap<String, Object>,
    /// 跨模块共享的字节码闭包登记表。
    functions: SharedRegistry,
    /// 已创建的模型对象，按类名登记，供 BindClass 解析嵌入模型与构造期查找。
    class_registry: HashMap<String, Rc<fan_object::Class>>,
    /// 跨 VM 共享的方法分派表集合（模型方法 / 基本类型扩展方法 / 命名类型扩展方法）。
    /// 主/子 VM 共享同一组表，使跨模块成员访问也能解析被导入模块登记的方法。
    method_tables: SharedMethodTables,
    /// 分段（mixfix）函数分派表：(根段名, 运行时签名) → (所属模块, 函数表索引)。
    /// 链接模块时按各分段函数的声明签名登记，MixfixCall 按实参类型重建签名查表。
    /// 主/子 VM 共享同一张表，支持跨模块分段调用。
    mixfix_registry: SharedMixfixRegistry,
    /// 已导入模块公开成员的裸名回退表：裸成员名 → 条目（唯一值或多模块歧义）。
    /// 局部/upvalue/全局均未命中时才查这里；按 VM 实例隔离，不跨模块泄漏。
    imported: HashMap<String, ImportedEntry>,
    /// 模块加载器；遇到 LoadModule 时按路径解析。未注入则导入语句报错。
    loader: Option<Box<dyn ModuleLoader>>,
    /// 当前沿调用栈传播的崩溃值（`崩溃了` 抛出的规范错误对象）。
    /// 栈展开期间一直保留，直到某帧 `稍后` 中的 `恢复()` 取走（置回 None）。
    pending_throw: Option<Object>,
    /// 当前驱动循环（[`Vm::run_to_depth`]）允许下探的最低帧深度边界。
    ///
    /// 函数帧 `返回` 使帧深度回落到该边界时，本次嵌套驱动即收口；正常 `execute`
    /// 顶层运行时此值为 0，入口帧只由 `Halt` 终止、不会走 `返回` 分支。
    drive_floor: usize,
    /// 协程/管道等并发资源的线程私有登记表：句柄 id → 真实管道/fiber。
    /// 阶段 A 单线程，不引入 Send/Sync；object 层句柄仅存种类与 id。
    /// 任务组 3/4 的 Spawn 与管道原生接入后开始读写，此前允许未读。
    #[allow(dead_code)]
    resources: crate::scheduler::ResourceTable,
    /// 协作式调度器：就绪 FIFO、等待集、当前 fiber 句柄（只存 id，执行态在 resources）。
    scheduler: Scheduler,
    /// 当前 fiber 入口帧正常返回时暂存的结果，随 FIBER_DONE_SENTINEL 交给事件循环登记。
    fiber_result: Option<Object>,
    /// 当前 fiber 因阻塞原生挂起时设置的恢复续体；snapshot_current 时搬进 Fiber，
    /// load_fiber 时据此压入交付值并把帧 ip 移到恢复点。
    pending_resume: Option<crate::scheduler::PendingResume>,
    /// 是否正运行在协程事件循环内（run_fiber_event_loop 置位）。
    ///
    /// 仅在此模式下，单函数帧的 `返回` 才代表一个独立 fiber 的结束（透出 FIBER_DONE
    /// 哨兵）；测试运行器等经 run_to_depth 的嵌套驱动里，单帧返回是普通子调用收口。
    in_fiber_event_loop: bool,
    /// 主 fiber 是否已在入口帧 Halt 终结。
    ///
    /// 主 fiber 终结后其执行态只留在 VM（不进资源表），资源位 MAIN_FIBER_ID 不再持有
    /// 可恢复的帧链。此后派生 fiber 再终结时，不得 `take_fiber(MAIN_FIBER_ID)` 重载主态
    /// （会取到空占位 fiber、帧深为 0 而 panic）；改为清空 current，交由事件循环收尾。
    main_finished: bool,
    /// 当前 fiber 的 `等待全部` 进行态，snapshot/load 时随 fiber 整体搬运。
    wait_all_state: Option<crate::scheduler::WaitAllState>,
    /// 当前 fiber 的 `选择` 进行态，snapshot/load 时随 fiber 整体搬运。
    select_state: Option<crate::scheduler::SelectState>,
    /// 主模块借用的生命周期标记（兼容既有 `Vm::new(&module, ..)` 签名）。
    _marker: std::marker::PhantomData<&'m ()>,
}

impl<'m> Vm<'m> {
    pub fn new(module: &'m ModuleChunk, runtime: Rc<RefCell<Runtime>>) -> Self {
        Self::for_module(MAIN_MODULE, module, runtime)
    }

    /// 以指定模块 ID 构造并立即链接的 VM（`MAIN_MODULE` 之外的 id 供模块加载器使用）。
    pub fn for_module(
        module_id: ModuleId,
        module: &'m ModuleChunk,
        runtime: Rc<RefCell<Runtime>>,
    ) -> Self {
        let mut vm = Self::new_unlinked(module_id, module, runtime);
        let module = Rc::clone(
            vm.modules
                .borrow()
                .get(&module_id)
                .expect("模块已在构造期登记"),
        );
        vm.link_module(module_id, &module);
        vm
    }

    /// 构造 VM 但不做任何模块链接（命名类型/扩展方法/分段函数/接口均未登记）。
    ///
    /// 供装配层在注入共享注册表（`with_shared_*`）之后再调用
    /// [`Vm::link_module`]，确保登记落在最终使用的共享表上，而不是构造期的
    /// 临时表（后者在替换后会被丢弃，造成跨模块分派表缺失）。
    pub fn new_unlinked(
        module_id: ModuleId,
        module: &'m ModuleChunk,
        runtime: Rc<RefCell<Runtime>>,
    ) -> Self {
        let mut table = HashMap::new();
        let main = Rc::new(module.clone());
        table.insert(module_id, Rc::clone(&main));
        Vm {
            modules: Rc::new(RefCell::new(table)),
            current_module: module_id,
            runtime,
            frames: Vec::new(),
            stack: Vec::new(),
            marks: Vec::new(),
            slots: Vec::new(),
            globals: HashMap::new(),
            functions: VmFunctionRegistry::shared(),
            class_registry: HashMap::new(),
            method_tables: Rc::new(RefCell::new(MethodTables::default())),
            mixfix_registry: Rc::new(RefCell::new(HashMap::new())),
            imported: HashMap::new(),
            loader: None,
            pending_throw: None,
            drive_floor: 0,
            resources: crate::scheduler::ResourceTable::new(),
            scheduler: Scheduler::new(),
            fiber_result: None,
            pending_resume: None,
            in_fiber_event_loop: false,
            main_finished: false,
            wait_all_state: None,
            select_state: None,
            _marker: std::marker::PhantomData,
        }
    }

    /// 把主模块（id=0）登记到当前持有的各共享表。仅在 `new_unlinked` +
    /// `with_shared_*` 装配路径下需要；普通 [`Vm::new`] 已自动完成链接。
    pub fn link_main_module(&mut self) {
        let main = Rc::clone(
            self.modules
                .borrow()
                .get(&MAIN_MODULE)
                .expect("主模块已在构造期登记"),
        );
        self.link_module(MAIN_MODULE, &main);
    }

    /// 把一个模块的命名类型、扩展方法、分段函数、接口登记到本 VM 的共享表。
    ///
    /// 命名类型/接口写入 Runtime（主/子 VM 共享同一 Runtime）；扩展方法与分段函数
    /// 写入本 VM 持有的共享注册表。装配层在 `new_unlinked` + `with_shared_*` 之后
    /// 调用，确保登记落在最终使用的共享表上。
    pub fn link_module(&mut self, id: ModuleId, module: &ModuleChunk) {
        self.register_named_types(module);
        self.register_primitive_methods(id, module);
        self.register_mixfix_functions(id, module);
        self.register_interfaces(module);
    }

    /// 登记模块内声明的自定义命名类型到 Runtime，供 `是`/`转为` 与类型名构造使用。
    fn register_named_types(&mut self, module: &ModuleChunk) {
        for chunk in &module.named_types {
            let base = fan_ast::DeclType(chunk.base_members.join("|"));
            let nt = fan_object::NamedType::new(chunk.name.clone(), base);
            self.runtime.borrow_mut().register_named_type(nt);
        }
    }

    /// 登记模块内声明的接口到 Runtime，并递归展平嵌入接口的方法集。
    ///
    /// 接口先按原样注册以支持同文件前向引用，再展平嵌入（带环检测、同名签名冲突报错），
    /// 与 tree 求值器 `eval_interface_stmt`/`flatten_interface` 的两阶段注册一致。
    fn register_interfaces(&mut self, module: &ModuleChunk) {
        // 第一阶段：原样注册，使展平能按名解析同模块内前向定义的接口。
        for chunk in &module.interfaces {
            let mut iface = fan_object::Interface::new(chunk.name.clone());
            for m in &chunk.methods {
                iface.methods.insert(
                    m.name.clone(),
                    fan_ast::InterfaceMethodSig {
                        name: m.name.clone(),
                        params: Self::sig_params(m),
                        return_types: Self::sig_types(&m.return_types),
                        pos: fan_ast::Position::default(),
                    },
                );
            }
            iface.embeds = chunk.embeds.clone();
            self.runtime.borrow_mut().register_interface(Rc::new(iface));
        }
        // 第二阶段：逐个展平嵌入并覆盖注册。
        for chunk in &module.interfaces {
            let mut iface = match self.runtime.borrow().lookup_interface(&chunk.name) {
                Some(iface) => (*iface).clone(),
                None => continue,
            };
            if self.flatten_interface(&mut iface, &mut Vec::new()).is_ok() {
                self.runtime.borrow_mut().register_interface(Rc::new(iface));
            }
        }
    }

    /// 把接口方法签名里的参数类型还原为 AST 参数（仅类型参与比对，名字留空）。
    fn sig_params(m: &fan_code::chunk::InterfaceMethodChunk) -> Vec<fan_ast::Parameter> {
        m.param_types
            .iter()
            .map(|t| fan_ast::Parameter {
                name: String::new(),
                type_: fan_ast::DeclType(t.clone()),
                variadic: false,
                default: None,
            })
            .collect()
    }

    /// 把字符串类型名列表还原为 AST 声明类型。
    fn sig_types(types: &[String]) -> Vec<fan_ast::DeclType> {
        types.iter().map(|t| fan_ast::DeclType(t.clone())).collect()
    }

    /// 递归展平接口嵌入：把被嵌入接口的方法并入本接口，带环检测与同名签名冲突报错。
    fn flatten_interface(
        &self,
        iface: &mut fan_object::Interface,
        visiting: &mut Vec<String>,
    ) -> VmResult<()> {
        let embed_names = iface.embeds.clone();
        for embed_name in &embed_names {
            if visiting.iter().any(|n| n == embed_name) {
                return Err(VmError::new(format!("检测到接口循环嵌入：{embed_name}")));
            }
            let embed = match self.runtime.borrow().lookup_interface(embed_name) {
                Some(embed) => embed,
                None => {
                    return Err(VmError::new(format!(
                        "接口 {} 嵌入了未定义的接口 {}",
                        iface.name, embed_name
                    )));
                }
            };
            visiting.push(embed_name.clone());
            let mut embed_flat = (*embed).clone();
            self.flatten_interface(&mut embed_flat, visiting)?;
            visiting.pop();
            for (name, method) in embed_flat.methods {
                if let Some(existing) = iface.methods.get(&name) {
                    let conflict = fan_object::interface_sig_conflict(existing, &method);
                    if !conflict.is_empty() {
                        return Err(VmError::new(format!(
                            "接口 {} 中方法 {} 的签名冲突（{}）",
                            iface.name, name, conflict
                        )));
                    }
                    continue;
                }
                iface.methods.insert(name, method);
            }
        }
        Ok(())
    }

    /// 登记一个模块中全部基本类型扩展方法，按接收者运行时类型标识建索引。
    fn register_primitive_methods(&mut self, id: ModuleId, module: &ModuleChunk) {
        let mut tables = self.method_tables.borrow_mut();
        for method in &module.methods {
            let target = MethodTarget {
                module_id: id,
                fn_index: method.function_index,
                closure: None,
            };
            if method.primitive {
                if let Some(kind) = fan_object::primitive_kind_from_name(&method.class_name) {
                    tables
                        .primitive
                        .insert((kind.to_string(), method.method_name.clone()), target);
                }
            } else if self
                .runtime
                .borrow()
                .lookup_named_type(&method.class_name)
                .is_some()
            {
                // 自定义命名类型的扩展方法登记在类型自己的名下，成员访问时优先于底层类型。
                tables.named.insert(
                    (method.class_name.clone(), method.method_name.clone()),
                    target,
                );
            }
        }
    }

    /// 登记模块内的分段函数到 mixfix 分派表，键为 (根段名, 声明期类型签名)。
    ///
    /// 同一模块内重复签名已在 parser 阶段报错，这里后登记的同名条目仅作为跨模块
    /// 场景的确定性兜底；运行时按实参重建的签名与声明签名同构，可直接精确查表。
    fn register_mixfix_functions(&mut self, id: ModuleId, module: &ModuleChunk) {
        for (index, func) in module.functions.iter().enumerate() {
            if let Some(mixfix) = &func.mixfix {
                self.mixfix_registry.borrow_mut().insert(
                    (mixfix.root.clone(), mixfix.signature.clone()),
                    MixfixTarget {
                        module_id: id,
                        fn_index: index as u16,
                        closure: None,
                    },
                );
            }
        }
    }

    /// 注册一个已链接的外部模块块。供模块加载器在执行前/执行中装配。
    pub fn register_module(&mut self, id: ModuleId, module: Rc<ModuleChunk>) {
        self.link_module(id, &module);
        self.modules.borrow_mut().insert(id, module);
    }

    /// 当前共享模块表句柄，供加载子模块的子 VM 与加载器复用。
    pub fn shared_modules(&self) -> SharedModules {
        Rc::clone(&self.modules)
    }

    /// 注入外部共享模块表，使子 VM 与主 VM 看到同一组已链接模块。
    pub fn with_shared_modules(mut self, modules: SharedModules) -> Self {
        self.modules = modules;
        self
    }

    /// 注入模块加载器，使 `导入` 语句可在运行期解析外部模块。
    pub fn with_loader(mut self, loader: Box<dyn ModuleLoader>) -> Self {
        self.loader = Some(loader);
        self
    }

    /// 暴露共享注册表，供加载子模块的子 VM 复用同一张闭包身份表。
    pub fn shared_registry(&self) -> SharedRegistry {
        Rc::clone(&self.functions)
    }

    /// 注入外部共享注册表，使子 VM 与主 VM 共享闭包身份表（跨模块调用）。
    pub fn with_shared_registry(mut self, registry: SharedRegistry) -> Self {
        self.functions = registry;
        self
    }

    /// 暴露共享的分段函数分派表，供加载子模块的子 VM 复用同一张表。
    pub fn shared_mixfix_registry(&self) -> SharedMixfixRegistry {
        Rc::clone(&self.mixfix_registry)
    }

    /// 注入外部共享的分段函数分派表，使子 VM 与主 VM 共享（跨模块分段调用）。
    ///
    /// 仅在 `new_unlinked` 装配路径下使用：替换后由调用方执行
    /// [`Vm::link_main_module`] 把主模块登记到新表。
    pub fn with_shared_mixfix_registry(mut self, registry: SharedMixfixRegistry) -> Self {
        self.mixfix_registry = registry;
        self
    }

    /// 暴露共享的方法分派表集合，供加载子模块的子 VM 复用同一组表。
    pub fn shared_method_tables(&self) -> SharedMethodTables {
        Rc::clone(&self.method_tables)
    }

    /// 注入外部共享的方法分派表集合，使子 VM 与主 VM 共享（跨模块方法分派）。
    ///
    /// 仅在 `new_unlinked` 装配路径下使用：替换后由调用方执行
    /// [`Vm::link_main_module`] 把主模块登记到新表。
    pub fn with_shared_method_tables(mut self, tables: SharedMethodTables) -> Self {
        self.method_tables = tables;
        self
    }

    /// 执行模块入口块，返回入口的最终值。
    pub fn run(&mut self) -> VmResult<Object> {
        self.run_module(self.current_module)
    }

    /// 以指定模块 ID 的身份执行入口块（模块加载器用子 VM 执行被导入模块时使用）。
    ///
    /// 所有 VM 执行入口（主模块与子模块加载）都经此函数，故在此统一安装线程局部
    /// 重入桥：FFI C 回调可在任意模块的 native 调用栈内回到本 VM 的凡函数。嵌套
    /// 执行时 hook 栈按层配对，子 VM 结束即恢复外层 hook。
    pub fn run_module(&mut self, module_id: ModuleId) -> VmResult<Object> {
        crate::bridge::with_vm(self as *mut Self, || self.run_module_inner(module_id))
    }

    fn run_module_inner(&mut self, module_id: ModuleId) -> VmResult<Object> {
        // 确认目标模块已链接，未链接则提前报错而非在取指时 panic。
        self.module_chunk(module_id)?;
        let base = self.slots.len();
        self.frames.push(Frame::entry(module_id, base));

        // 统一 fiber 模型：主模块作为主 fiber 运行。无协程派生时事件循环等价于
        // 原来的单次 execute（不会产生 swap），保持既有零回归行为。
        self.scheduler.set_current(MAIN_FIBER_ID);
        let result = self.run_fiber_event_loop();
        // 主 fiber 终结时已 clear_current；兜底确保不残留。
        self.scheduler.clear_current();

        self.frames.pop();
        match result {
            Err(e) if e.message == THROW_SENTINEL => {
                // 一路无人 恢复：把哨兵转成对外的「未恢复的崩溃」错误（保留错误码）。
                let thrown = self.pending_throw.clone().unwrap_or(Object::Nil);
                self.pending_throw = None;
                Err(Self::uncaught_throw_error(&thrown))
            }
            other => other,
        }
    }

    /// 读取最近一次入口执行后、入口槽位 `slot` 中的值（供模块加载器回收导出）。
    ///
    /// 模块入口帧已弹出，但其槽位仍保留在 `slots` 中（未被后续调用覆盖时），
    /// 因此按入口帧记录的基址读取。调用方需在入口 `run` 之后、任何嵌套调用
    /// 回收槽位之前立即读取。
    pub fn entry_slot(&self, entry_base: usize, slot: u16) -> Object {
        self.slots
            .get(entry_base + slot as usize)
            .cloned()
            .unwrap_or(Object::Nil)
    }

    /// 当前 `slots` 长度，模块加载器据此记录入口帧基址。
    pub fn slots_len(&self) -> usize {
        self.slots.len()
    }

    fn module_chunk(&self, id: ModuleId) -> VmResult<Rc<ModuleChunk>> {
        self.modules
            .borrow()
            .get(&id)
            .cloned()
            .ok_or_else(|| VmError::new(format!("模块 {id} 未链接到 VM")))
    }

    fn current_chunk(&self) -> std::cell::Ref<'_, Chunk> {
        let frame = self.frames.last().expect("执行时必须存在调用帧");
        let modules = self.modules.borrow();
        // 安全：返回的 Ref 借用 modules，调用方仅在单条指令内即时使用，
        // 不会跨会触发模块表变更的语句。用 Ref::map 投影到具体 Chunk。
        std::cell::Ref::map(modules, |table| {
            let module = table.get(&frame.module_id).expect("帧模块已链接");
            if frame.function_index == Frame::ENTRY {
                &module.entry
            } else {
                &module.functions[frame.function_index as usize].body
            }
        })
    }

    fn line_at(&self, chunk: &Chunk, frame: &Frame) -> Option<u32> {
        // 指令序号难以由字节偏移直接得到，行号表仅作最佳努力：VM 在出错时
        // 主要依赖偏移；这里保留接口，后续可建偏移→行号映射。
        let _ = (chunk, frame);
        None
    }

    /// 顶层执行入口：持续取指直到入口帧遇到 `Halt`，返回值栈顶结果。
    ///
    /// 帧循环化后函数调用不再递归本方法：调用指令只 `enter_call_frame` 建帧，
    /// 由本循环的后续迭代驱动新帧；`返回` 经 `handle_frame_return` 就地弹帧。
    fn execute(&mut self) -> VmResult<Object> {
        loop {
            // 入口帧的 Halt 终结整次执行；其余控制流（含调用/返回/抛出）都在 steps 内消化。
            let is_halt = {
                let chunk = self.current_chunk().clone();
                let frame = self.frames.last().expect("帧存在");
                matches!(
                    chunk.code.get(frame.ip).and_then(|b| Opcode::from_code(*b)),
                    Some(Opcode::Halt)
                )
            };
            if is_halt {
                // 消费掉 Halt 指令，保持 ip 语义与旧实现一致。
                self.frames.last_mut().expect("帧存在").ip += 1;
                return Ok(self.stack.last().cloned().unwrap_or(Object::Nil));
            }
            self.execute_steps()?;
        }
    }

    /// 执行单条指令（取指-译码-分派）。函数调用在此建帧并由外层循环驱动，
    /// `返回`/抛出在此就地弹帧或展开，不再沿 Rust 调用栈递归。
    fn execute_steps(&mut self) -> VmResult<()> {
        let chunk = self.current_chunk().clone();
        let offset = self.frames.last().expect("帧存在").ip;
        let byte = *chunk
            .code
            .get(offset)
            .ok_or_else(|| VmError::new("指令流意外结束，缺少 Halt/Return"))?;
        let template = Opcode::from_code(byte)
            .ok_or_else(|| VmError::new(format!("未知操作码 {byte}")).at(offset, None))?;
        self.frames.last_mut().expect("帧存在").ip += 1;

        match template {
            Opcode::Halt => {
                // Halt 由顶层 execute 预判处理；走到这里说明在嵌套驱动中遇到，
                // 直接返回，交由调用方按帧深度判定收口。
                return Ok(());
            }
            Opcode::Const(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let value = chunk
                    .constants
                    .get(idx)
                    .map(const_to_object)
                    .ok_or_else(|| VmError::new(format!("常量索引 {idx} 越界")))?;
                self.stack.push(value);
            }
            Opcode::Pop => {
                self.stack
                    .pop()
                    .ok_or_else(|| VmError::new("Pop 时值栈为空"))?;
            }
            Opcode::Dup => {
                let top = self
                    .stack
                    .last()
                    .cloned()
                    .ok_or_else(|| VmError::new("Dup 时值栈为空"))?;
                self.stack.push(top);
            }
            Opcode::LoadLocal(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let base = self.frames.last().expect("帧存在").slot_base;
                let value = self.slots.get(base + idx).cloned().unwrap_or(Object::Nil);
                self.stack.push(value);
            }
            Opcode::StoreLocal(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let value = self
                    .stack
                    .pop()
                    .ok_or_else(|| VmError::new("StoreLocal 时值栈为空"))?;
                let base = self.frames.last().expect("帧存在").slot_base;
                self.set_slot(base, idx, value);
            }
            Opcode::LoadGlobal(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let name = self.string_const(&chunk, idx)?;
                if let Some(value) = self.globals.get(&name).cloned() {
                    self.stack.push(value);
                } else if let Some(entry) = self.imported.get(&name) {
                    // 导入模块成员回退层：歧义裸用时报错，提示限定访问。
                    if entry.is_ambiguous() {
                        return Err(VmError::new(format!(
                            "名字 {} 在模块 [{}] 中冲突，请用 模块名.{} 限定访问",
                            name,
                            entry.sources.join("、"),
                            name
                        )));
                    }
                    self.stack.push(entry.value.clone());
                } else if let Some(builtin) = self.resolve_native(&name) {
                    self.stack.push(Object::Builtin(builtin));
                } else {
                    return Err(VmError::new(format!("未定义的名字：{name}")));
                }
            }
            Opcode::StoreGlobal(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let name = self.string_const(&chunk, idx)?;
                let value = self
                    .stack
                    .pop()
                    .ok_or_else(|| VmError::new("StoreGlobal 时值栈为空"))?;
                self.globals.insert(name, value);
            }
            Opcode::Jump(_) => {
                let target = self.read_u32(&chunk)? as usize;
                self.frames.last_mut().expect("帧存在").ip = target;
            }
            Opcode::JumpIfFalse(_) | Opcode::JumpIfTrue(_) => {
                let target = self.read_u32(&chunk)? as usize;
                let cond = self
                    .stack
                    .last()
                    .cloned()
                    .ok_or_else(|| VmError::new("条件跳转时值栈为空"))?;
                let truthy = is_truthy(&cond);
                let take = matches!(template, Opcode::JumpIfTrue(_)) == truthy
                    || matches!(template, Opcode::JumpIfFalse(_)) && !truthy;
                if take {
                    self.frames.last_mut().expect("帧存在").ip = target;
                }
            }
            Opcode::Return => {
                let result = self.stack.last().cloned().unwrap_or(Object::Nil);
                self.handle_frame_return(result, false)?;
            }
            Opcode::ReturnLocal(_) => {
                let slot = self.read_u16(&chunk)? as usize;
                let frame = self.frames.last().ok_or_else(|| VmError::new("无调用帧"))?;
                let abs = frame.slot_base + slot;
                // 记录返回值来源槽：帧退出执行完 稍后 后据此重读，纳入 defer 改写。
                self.frames.last_mut().expect("帧存在").return_slot = Some(abs);
                let result = self.slots.get(abs).cloned().unwrap_or(Object::Nil);
                self.handle_frame_return(result, false)?;
            }
            Opcode::MakeClosure(_) => {
                let index = self.read_u16(&chunk)?;
                let module_id = self
                    .frames
                    .last()
                    .map(|f| f.module_id)
                    .unwrap_or(MAIN_MODULE);
                let func = self
                    .module_chunk(module_id)?
                    .functions
                    .get(index as usize)
                    .cloned()
                    .ok_or_else(|| VmError::new(format!("函数表索引 {index} 越界")))?;
                // 按编译期描述逐个解析 upvalue：来自外层局部槽则取/建 open 句柄，
                // 来自外层 upvalue 则直接复用同一句柄，保证跨层共享同一存储。
                let mut upvalues: Vec<Upvalue> = Vec::with_capacity(func.upvalues.len());
                for desc in &func.upvalues {
                    let upvalue = if desc.from_local {
                        self.capture_local(desc.index)?
                    } else {
                        self.capture_upvalue(desc.index)?
                    };
                    upvalues.push(upvalue);
                }
                // 分段函数：把携带持久 upvalue 的闭包补登到共享分派表，使跨模块
                // 调用（被导入模块入口帧已弹出）也能解析函数体引用的兄弟顶层名。
                if let Some(mixfix) = &func.mixfix {
                    let target = MixfixTarget {
                        module_id,
                        fn_index: index,
                        closure: Some(Rc::new(Closure {
                            module_id,
                            function_index: index,
                            upvalues: upvalues.clone(),
                            receiver: None,
                        })),
                    };
                    self.mixfix_registry
                        .borrow_mut()
                        .insert((mixfix.root.clone(), mixfix.signature.clone()), target);
                }
                // 扩展方法：把携带持久 upvalue 的闭包补登到共享方法表，使跨模块
                // 成员访问（被导入模块入口帧已弹出）也能解析方法体引用的兄弟顶层名。
                let method_entry = self
                    .module_chunk(module_id)?
                    .methods
                    .iter()
                    .find(|m| m.function_index == index)
                    .cloned();
                if let Some(method) = method_entry {
                    let closure = Rc::new(Closure {
                        module_id,
                        function_index: index,
                        upvalues: upvalues.clone(),
                        receiver: None,
                    });
                    let target = MethodTarget {
                        module_id,
                        fn_index: index,
                        closure: Some(closure),
                    };
                    let mut tables = self.method_tables.borrow_mut();
                    if method.primitive {
                        if let Some(kind) = fan_object::primitive_kind_from_name(&method.class_name)
                        {
                            tables
                                .primitive
                                .insert((kind.to_string(), method.method_name.clone()), target);
                        }
                    } else {
                        // 命名类型扩展方法与模型方法都登记在非 primitive 表：
                        // 命名类型方法在 named 表，模型自身方法在 method 表。
                        if self
                            .runtime
                            .borrow()
                            .lookup_named_type(&method.class_name)
                            .is_some()
                        {
                            tables.named.insert(
                                (method.class_name.clone(), method.method_name.clone()),
                                target,
                            );
                        } else {
                            tables.method.insert(
                                (method.class_name.clone(), method.method_name.clone()),
                                target,
                            );
                        }
                    }
                }
                let value = self
                    .functions
                    .borrow_mut()
                    .make_closure(module_id, index, &func.name, upvalues);
                self.stack.push(value);
            }
            Opcode::LoadUpvalue(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let cell = self.frame_upvalue(idx)?;
                self.stack.push(cell.borrow().clone());
            }
            Opcode::StoreUpvalue(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let value = self
                    .stack
                    .pop()
                    .ok_or_else(|| VmError::new("StoreUpvalue 时值栈为空"))?;
                let cell = self.frame_upvalue(idx)?;
                *cell.borrow_mut() = value.clone();
                // 写穿透：该 cell 若同时是某外层帧的 open upvalue，则同步回
                // 其源头局部槽，使外层函数直接读局部变量（如 返回 数）能看到
                // 嵌套闭包经 upvalue 的写入；帧退出时槽→cell 回写也不再覆盖。
                let cell_ptr = Rc::as_ptr(&cell) as usize;
                for frame in self.frames.iter() {
                    if let Some((abs_pos, _)) = frame
                        .open_upvalues
                        .iter()
                        .find(|(pos, up)| *pos != usize::MAX && Rc::as_ptr(up) as usize == cell_ptr)
                    {
                        if let Some(slot) = self.slots.get_mut(*abs_pos) {
                            *slot = value.clone();
                        }
                    }
                }
            }
            Opcode::Call(_) => {
                let argc = self.read_u8(&chunk)? as usize;
                self.call_value(argc)?;
            }
            Opcode::Spawn(_) => {
                let argc = self.read_u8(&chunk)? as usize;
                self.spawn_fiber(argc)?;
            }
            Opcode::MixfixCall(_, _) => {
                let info_index = self.read_u16(&chunk)? as usize;
                let argc = self.read_u8(&chunk)? as usize;
                let module_id = self
                    .frames
                    .last()
                    .map(|f| f.module_id)
                    .unwrap_or(MAIN_MODULE);
                self.call_mixfix(module_id, info_index, argc)?;
            }
            Opcode::CallIfFunc => {
                let callee = self
                    .stack
                    .last()
                    .cloned()
                    .ok_or_else(|| VmError::new("CallIfFunc 时值栈为空"))?;
                if is_callable(&callee) {
                    // 弹出再以零参调用，结果压栈。
                    self.stack.pop();
                    self.call_value(0)?;
                }
            }
            Opcode::UnpackTuple(_) => {
                let count = self.read_u16(&chunk)? as usize;
                let value = self
                    .stack
                    .pop()
                    .ok_or_else(|| VmError::new("UnpackTuple 时值栈为空"))?;
                let elements = match value {
                    Object::Tuple(items) => items,
                    other => {
                        return Err(VmError::new(format!(
                            "多目标解构要求元组，实际为 {}",
                            other.kind()
                        )))
                    }
                };
                if elements.len() < count {
                    return Err(VmError::new(format!(
                        "元组元素 {} 个，不足以解构 {count} 个目标",
                        elements.len()
                    )));
                }
                for element in elements.iter().take(count) {
                    self.stack.push(element.clone());
                }
            }
            Opcode::BuildTuple(_) => {
                let count = self.read_u16(&chunk)? as usize;
                let elements = self.pop_args(count)?;
                self.stack.push(Object::tuple(elements));
            }
            Opcode::ArgCount => {
                let argc = self.frames.last().expect("帧存在").argc;
                self.stack.push(Object::Int(argc as i64));
            }
            Opcode::BuildArray(_) => {
                let count = self.read_u16(&chunk)? as usize;
                let elements = self.pop_args(count)?;
                self.stack.push(Object::array(elements));
            }
            Opcode::BuildDict(_) => {
                let pairs = self.read_u16(&chunk)? as usize;
                // 栈上依次为 key0, value0, key1, value1 …，pop_args 保持顺序。
                let entries = self.pop_args(pairs * 2)?;
                let mut dict = fan_object::FanDict::new();
                let mut i = 0;
                while i < entries.len() {
                    let key = entries[i].clone();
                    let value = entries[i + 1].clone();
                    if !key.is_dict_key() {
                        return Err(VmError::new(format!("不支持的字典键类型：{}", key.kind())));
                    }
                    dict.set(key, value);
                    i += 2;
                }
                self.stack.push(Object::Dict(dict));
            }
            Opcode::GetIndex => {
                let index = self.pop_operand()?;
                let target = self.pop_operand()?;
                let value = self.get_index(&target, &index)?;
                self.stack.push(value);
            }
            Opcode::SetIndex => {
                let value = self.pop_operand()?;
                let index = self.pop_operand()?;
                let target = self.pop_operand()?;
                self.set_index(&target, &index, value)?;
            }
            Opcode::GetSlice => {
                let high = self.pop_operand()?;
                let low = self.pop_operand()?;
                let target = self.pop_operand()?;
                let result = self.get_slice(&target, &low, &high)?;
                self.stack.push(result);
            }
            Opcode::ToStr => {
                let value = self.pop_operand()?;
                self.stack.push(Object::string(value.inspect()));
            }
            Opcode::PushMark => {
                self.marks.push(self.stack.len());
            }
            Opcode::Spread => {
                let value = self.pop_operand()?;
                let Object::Array(arr) = value else {
                    return Err(VmError::new(format!(
                        "展开 ... 仅支持数组，实际是 {}",
                        value.kind()
                    )));
                };
                for element in arr.elements() {
                    self.stack.push(element);
                }
            }
            Opcode::SpreadDict => {
                let value = self.pop_operand()?;
                let Object::Dict(dict) = value else {
                    return Err(VmError::new(format!(
                        "字典展开 ... 仅支持字典，实际是 {}",
                        value.kind()
                    )));
                };
                // 按 key、value 顺序压回，供 BuildDictMarked 成对消费。
                for key in dict.keys() {
                    let val = dict.get(&key).unwrap_or(Object::Nil);
                    self.stack.push(key);
                    self.stack.push(val);
                }
            }
            Opcode::BuildArrayMarked => {
                let Some(mark) = self.marks.pop() else {
                    return Err(VmError::new("BuildArrayMarked 缺少配对的压入标记"));
                };
                if mark > self.stack.len() {
                    return Err(VmError::new("数组构建标记超出值栈深度"));
                }
                let elements = self.stack.split_off(mark);
                self.stack.push(Object::array(elements));
            }
            Opcode::BuildDictMarked => {
                let Some(mark) = self.marks.pop() else {
                    return Err(VmError::new("BuildDictMarked 缺少配对的压入标记"));
                };
                if mark > self.stack.len() {
                    return Err(VmError::new("字典构建标记超出值栈深度"));
                }
                let entries = self.stack.split_off(mark);
                if !entries.len().is_multiple_of(2) {
                    return Err(VmError::new("字典构建的键值必须成对出现"));
                }
                let mut dict = fan_object::FanDict::new();
                let mut i = 0;
                while i < entries.len() {
                    let key = entries[i].clone();
                    let value = entries[i + 1].clone();
                    if !key.is_dict_key() {
                        return Err(VmError::new(format!("不支持的字典键类型：{}", key.kind())));
                    }
                    dict.set(key, value);
                    i += 2;
                }
                self.stack.push(Object::Dict(dict));
            }
            Opcode::CallMarked => {
                // 标记在 callee 压栈前记录，栈布局为 [实参…, callee]，故实参数 = 标记后槽位 - 1。
                let argc = self.take_marked_count()? - 1;
                self.call_value(argc)?;
            }
            Opcode::CallNativeMarked(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let name = self.string_const(&chunk, idx)?;
                let argc = self.take_marked_count()?;
                // 展开实参路径的标记在首跑即被消费，无法安全重入；等待全部/选择 只接收
                // 固定实参、编译为非标记的 CallNative，故这里不应出现重入型原生。
                debug_assert!(
                    !Self::is_reenter_native(&name),
                    "重入型并发原生不支持展开实参（CallNativeMarked 无法重入）"
                );
                let resume_ip = self.frames.last().expect("帧存在").ip;
                self.call_native_resumable(&name, argc, resume_ip, false)?;
            }
            Opcode::BindClass(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let frame_module = self
                    .frames
                    .last()
                    .map(|f| f.module_id)
                    .unwrap_or(MAIN_MODULE);
                let module = self.module_chunk(frame_module)?;
                let class_chunk = module
                    .classes
                    .get(idx)
                    .ok_or_else(|| VmError::new(format!("类表索引 {idx} 越界")))?;
                let mut class = fan_object::Class::new(class_chunk.name.clone());
                class.native_name = class_chunk.native_name.clone();
                // 用字段声明构造零值字段元数据（类型信息不参与运行期，复用 any）。
                for (i, field_name) in class_chunk.fields.iter().enumerate() {
                    class.fields.push(fan_ast::FieldDecl {
                        pos: fan_ast::Position::default(),
                        name: field_name.clone(),
                        type_: fan_ast::DeclType::any(),
                        visibility: fan_ast::Visibility::File,
                        native_alias: class_chunk.field_aliases.get(i).cloned().flatten(),
                    });
                }
                // 解析嵌入模型：嵌入类必须已在同模块更早定义并登记。
                for embed_name in &class_chunk.embeds {
                    let embed_class =
                        self.class_registry
                            .get(embed_name)
                            .cloned()
                            .ok_or_else(|| {
                                VmError::new(format!(
                                    "模型 {} 嵌入的模型 {} 未定义",
                                    class_chunk.name, embed_name
                                ))
                            })?;
                    class.embeds.push(embed_class);
                }
                let class_rc = Rc::new(class);
                self.class_registry
                    .insert(class_chunk.name.clone(), Rc::clone(&class_rc));
                // 登记本模块中属于该模型的字节码方法，供 GetMember 构造绑定闭包。
                // 基本类型扩展方法在 register_module 链接时另行登记，此处跳过。
                for method in &module.methods {
                    if method.class_name == class_chunk.name && !method.primitive {
                        self.method_tables.borrow_mut().method.insert(
                            (method.class_name.clone(), method.method_name.clone()),
                            MethodTarget {
                                module_id: frame_module,
                                fn_index: method.function_index,
                                closure: None,
                            },
                        );
                    }
                }
                self.stack.push(Object::Class(class_rc));
            }
            Opcode::NewInstance(_, _) => {
                let name_idx = self.read_u16(&chunk)? as usize;
                let pair_count = self.read_u8(&chunk)? as usize;
                let class_name = self.string_const(&chunk, name_idx)?;
                self.new_composite_instance(pair_count, Some(&class_name))?;
            }
            Opcode::NewInstanceDynamic(_) => {
                let pair_count = self.read_u8(&chunk)? as usize;
                self.new_composite_instance(pair_count, None)?;
            }
            Opcode::LoadModule(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let path = self.string_const(&chunk, idx)?;
                let module = match self.loader.as_mut() {
                    Some(loader) => loader.load(&path)?,
                    None => return Err(VmError::new(format!("未注入模块加载器，无法导入 {path}"))),
                };
                self.stack.push(module);
            }
            Opcode::ImportNames(..) => {
                let path_idx = self.read_u16(&chunk)? as usize;
                let alias_idx = self.read_u16(&chunk)? as usize;
                let path = self.string_const(&chunk, path_idx)?;
                let alias = self.string_const(&chunk, alias_idx)?;
                let module = match self.loader.as_mut() {
                    Some(loader) => loader.load(&path)?,
                    None => return Err(VmError::new(format!("未注入模块加载器，无法导入 {path}"))),
                };
                if let Object::Module(m) = &module {
                    self.register_imported(&alias, &m.borrow());
                }
                self.stack.push(module);
            }
            Opcode::GetMember(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let name = self.string_const(&chunk, idx)?;
                let object = self.pop_operand()?;
                let value = self.get_member(&object, &name)?;
                self.stack.push(value);
            }
            Opcode::SetMember(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let name = self.string_const(&chunk, idx)?;
                let value = self.pop_operand()?;
                let object = self.pop_operand()?;
                self.set_member(&object, &name, value)?;
            }
            Opcode::ForStep(..) => {
                let tag = self.read_u8(&chunk)?;
                let iter_slot = self.read_u16(&chunk)? as usize;
                let counter_slot = self.read_u16(&chunk)? as usize;
                let elem_slot = self.read_u16(&chunk)? as usize;
                let index_slot = self.read_u16(&chunk)? as usize;
                self.for_step(tag, iter_slot, counter_slot, elem_slot, index_slot)?;
            }
            Opcode::CallNative(_, _) => {
                let idx = self.read_u16(&chunk)? as usize;
                let argc = self.read_u8(&chunk)? as usize;
                let name = self.string_const(&chunk, idx)?;
                // 此时 ip 已越过整条 CallNative。一次性原语用 after_ip 作恢复点；
                // 重入型原语（等待全部/选择）需回到指令起点重跑。指令总长 = 1 字节操作码
                // + operand_size（u16 常量索引 + u8 实参数 = 3 字节操作数），即 after_ip - 4。
                let after_ip = self.frames.last().expect("帧存在").ip;
                let reenter = Self::is_reenter_native(&name);
                let resume_ip = if reenter {
                    after_ip - (1 + template.operand_size())
                } else {
                    after_ip
                };
                self.call_native_resumable(&name, argc, resume_ip, reenter)?;
            }
            Opcode::BinOp(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let op = self.string_const(&chunk, idx)?;
                let right = self.pop_operand()?;
                let left = self.pop_operand()?;
                let result = crate::ops::apply_binary(&op, left, right)
                    .map_err(|e| self.decorate(&chunk, e))?;
                self.stack.push(result);
            }
            Opcode::UnaryOp(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let op = self.string_const(&chunk, idx)?;
                let operand = self.pop_operand()?;
                let result =
                    crate::ops::apply_unary(&op, operand).map_err(|e| self.decorate(&chunk, e))?;
                self.stack.push(result);
            }
            Opcode::Throw => {
                // `崩溃了(描述)`：弹出描述值，构造携带调用栈的规范错误对象，
                // 记入 pending_throw 并以哨兵错误触发栈展开。
                let raw = self
                    .stack
                    .pop()
                    .ok_or_else(|| VmError::new("崩溃了 缺少错误描述"))?;
                // 实参已是错误值则原样透传（保留错误码/详情/原因链，仅缺栈时补栈），
                // 避免把带码错误重新文本化而丢码；其它类型按文本新建错误值。
                let throw_value = match &raw {
                    Object::Error(cell) => {
                        let stack = self.runtime.borrow().stack();
                        if cell.borrow().stack.is_empty() && !stack.is_empty() {
                            cell.borrow_mut().stack = stack;
                        }
                        raw
                    }
                    _ => {
                        let message = match &raw {
                            Object::Str(s) => s.to_string(),
                            other => other.inspect(),
                        };
                        let mut value = fan_object::ErrorValue::new(message);
                        let stack = self.runtime.borrow().stack();
                        if !stack.is_empty() {
                            value.stack = stack;
                        }
                        Object::Error(Rc::new(RefCell::new(value)))
                    }
                };
                self.pending_throw = Some(throw_value);
                // 帧循环化后不靠 Rust 栈展开：显式逐帧退出，给每帧 稍后/恢复 接管机会。
                self.unwind_throw()?;
            }
            Opcode::Recover => {
                // `恢复()`：取走当前待恢复的崩溃值（取走即视为已处理，停止传播）。
                let value = self.pending_throw.clone().unwrap_or(Object::Nil);
                self.pending_throw = None;
                self.stack.push(value);
            }
            Opcode::RegisterDefer => {
                // 弹出栈顶零参延迟闭包，登记到当前函数帧的 稍后 队列。
                let closure = self
                    .stack
                    .pop()
                    .ok_or_else(|| VmError::new("RegisterDefer 时缺少延迟闭包"))?;
                let frame = self
                    .frames
                    .last_mut()
                    .ok_or_else(|| VmError::new("稍后 只能在函数内使用"))?;
                frame.defers.push(crate::frame::Deferred { closure });
            }
            Opcode::TypeTest(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let type_name = self.string_const(&chunk, idx)?;
                let value = self.pop_operand()?;
                let ok = self.value_is_type(&value, &type_name);
                self.stack.push(Object::Bool(ok));
            }
            Opcode::TypeCast(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let type_name = self.string_const(&chunk, idx)?;
                let value = self.pop_operand()?;
                let (result, ok) = self.type_cast(&value, &type_name);
                self.stack
                    .push(Object::tuple(vec![result, Object::Bool(ok)]));
            }
            Opcode::NewNamed(_) => {
                let idx = self.read_u16(&chunk)? as usize;
                let type_name = self.string_const(&chunk, idx)?;
                let value = self.pop_operand()?;
                let wrapped = self.wrap_named(&type_name, &value)?;
                self.stack.push(wrapped);
            }
            Opcode::ApplyTag(..) => {
                let tag_idx = self.read_u16(&chunk)? as usize;
                let slot = self.read_u16(&chunk)?;
                let argc = self.read_u8(&chunk)? as usize;
                let frame_module = self
                    .frames
                    .last()
                    .map(|f| f.module_id)
                    .unwrap_or(MAIN_MODULE);
                self.apply_tag(frame_module, tag_idx, slot, argc)?;
            }
            other => {
                let line = self.line_at(&chunk, self.frames.last().expect("帧存在"));
                return Err(
                    VmError::new(format!("指令 {other:?} 尚未在 VM 中实现")).at(offset, line)
                );
            }
        }
        Ok(())
    }

    /// 应用一个标签到刚绑定到 `slot` 的函数：构造标签模型实例，查 Runtime 中已注册的
    /// 凡语言处理器并回调；处理器经标签上下文替换实现时，把新可调用值写回该槽。
    /// 未注册标签静默忽略（对齐 tree 的 apply_fan_tag_handler）。
    fn apply_tag(
        &mut self,
        module_id: ModuleId,
        tag_idx: usize,
        slot: u16,
        argc: usize,
    ) -> VmResult<()> {
        let module = self.module_chunk(module_id)?;
        let tag = module
            .tags
            .get(tag_idx)
            .cloned()
            .ok_or_else(|| VmError::new(format!("标签表索引 {tag_idx} 越界")))?;
        // 栈上参数顺序：位置参数（至多一个，写字段 `值`）在前，命名参数值按序在后。
        let values = self.pop_args(argc)?;
        let handler = self.runtime.borrow().lookup_fan_tag_handler(&tag.name);
        let Some(handler_marker) = handler else {
            return Ok(());
        };
        // 构造标签模型实例；解析不到同名模型时为 空（未注册模型不阻断）。
        let tag_instance = self.build_tag_instance(&tag, &values)?;
        let frame_base = self.frames.last().map(|f| f.slot_base).unwrap_or(0);
        let current = self.slot(frame_base, slot as usize);
        let ctx_value = Rc::new(TagContextValue::new(tag_instance, current.clone()));
        let context = Object::TagContext(Rc::clone(&ctx_value));
        // 处理器是 MakeClosure 产出的字节码闭包标记（在闭包身份表可查），按字节码回调。
        let callee = Object::Func(handler_marker);
        self.invoke_handler(callee, vec![context])?;
        if let Some(replacement) = ctx_value.replacement() {
            let new_value = Object::Func(replacement);
            let base = self.frames.last().map(|f| f.slot_base).unwrap_or(0);
            self.set_slot(base, slot as usize, new_value);
        }
        Ok(())
    }

    /// 按标签元数据与已求值参数构造标签模型实例；无同名模型时返回 空。
    fn build_tag_instance(
        &mut self,
        tag: &fan_code::chunk::TagChunk,
        values: &[Object],
    ) -> VmResult<Object> {
        let Some(class) = self.class_registry.get(&tag.name).cloned() else {
            return Ok(Object::Nil);
        };
        // 复用零值实例化，预置全部字段（含嵌入），set_field_value 才能命中同名字段。
        let inst = self.new_zero_instance(&class)?;
        let mut cursor = 0usize;
        if tag.has_positional {
            let value = values.get(cursor).cloned().unwrap_or(Object::Nil);
            self.write_tag_field(&inst, &class, "值", value)?;
            cursor += 1;
        }
        for field in &tag.named_names {
            let value = values.get(cursor).cloned().unwrap_or(Object::Nil);
            self.write_tag_field(&inst, &class, field, value)?;
            cursor += 1;
        }
        Ok(Object::Instance(inst))
    }

    /// 写入标签实例字段；模型缺该字段时报错（对齐 tree write_tag_field）。
    fn write_tag_field(
        &mut self,
        inst: &Rc<fan_object::Instance>,
        class: &Rc<fan_object::Class>,
        name: &str,
        value: Object,
    ) -> VmResult<()> {
        inst.set_field_value(name, value)
            .map_err(|_| VmError::new(format!("标签模型 {} 没有字段 {}", class.name, name)))
    }

    /// 以单参方式调用一个可调用值（标签处理器），复用字节码/内建分派，丢弃返回值。
    fn invoke_handler(&mut self, callee: Object, args: Vec<Object>) -> VmResult<()> {
        let closure = self.functions.borrow().lookup(&callee);
        if let Some(closure) = closure {
            let module_id = closure.module_id;
            let index = closure.function_index;
            let upvalues = closure.upvalues.clone();
            drop(closure);
            // 建帧后同步驱动到帧深度回落，保证处理器整体执行完再返回（帧循环化后
            // 不再递归 execute，改用 run_to_depth 跑完这个嵌套子调用）。
            let target = self.frames.len();
            self.enter_call_frame(module_id, index, upvalues, args)?;
            self.run_to_depth(target)?;
            // 调用把返回值压在值栈上，处理器的返回值无意义，弹出丢弃。
            self.stack.pop();
            return Ok(());
        }
        match callee {
            Object::Builtin(builtin) => {
                self.invoke_builtin(&builtin, args)?;
                self.stack.pop();
                Ok(())
            }
            other => Err(VmError::new(format!(
                "标签处理器不可调用：{}",
                other.kind()
            ))),
        }
    }

    /// FFI 回调重入：在当前 VM 内同步调用一个字节码/原生凡函数并取回单个返回值。
    ///
    /// 由 fan-vm 的线程局部 hook 经 C 跳板调用。仅支持同线程同步重入；通过
    /// `run_to_depth` 把子调用驱动到帧深度回落，复用既有帧栈与深度守卫。
    pub fn invoke_callback(&mut self, callee: Object, args: Vec<Object>) -> VmResult<Object> {
        let closure = self.functions.borrow().lookup(&callee);
        if let Some(closure) = closure {
            let module_id = closure.module_id;
            let index = closure.function_index;
            let upvalues = closure.upvalues.clone();
            drop(closure);
            let target = self.frames.len();
            self.enter_call_frame(module_id, index, upvalues, args)?;
            self.run_to_depth(target)?;
            // 子调用把返回值压在值栈上，弹出作为回调返回。
            return Ok(self.stack.pop().unwrap_or(Object::Nil));
        }
        // 原生内建（含 `定义 原生` 包装）：直接走内建调用并取其结果。
        match callee {
            Object::Builtin(builtin) => {
                self.invoke_builtin(&builtin, args)?;
                // invoke_builtin 经 push_call_result 压入单个结果（多返回已收束为元组）。
                Ok(self.stack.pop().unwrap_or(Object::Nil))
            }
            other => Err(VmError::new(format!("回调值不可调用：{}", other.kind()))),
        }
    }

    /// 把一个已导入模块的全部公开成员登记到裸名回退表。
    ///
    /// 同一裸名首次登记为唯一来源；再次由别的模块登记则累积来源进入歧义状态。
    /// 同一模块重复导入（加载器缓存命中）按别名去重，不误报歧义。
    fn register_imported(&mut self, alias: &str, module: &fan_object::ModuleValue) {
        for (name, value) in &module.exports {
            let entry = self
                .imported
                .entry(name.clone())
                .or_insert_with(|| ImportedEntry {
                    value: value.clone(),
                    sources: Vec::new(),
                });
            if !entry.sources.iter().any(|s| s == alias) {
                entry.sources.push(alias.to_string());
            }
            if entry.sources.len() == 1 {
                entry.value = value.clone();
            }
        }
    }

    fn call_value(&mut self, argc: usize) -> VmResult<()> {
        let callee = self
            .stack
            .pop()
            .ok_or_else(|| VmError::new("Call 时缺少可调用对象"))?;
        let args = self.pop_args(argc)?;
        let closure = self.functions.borrow().lookup(&callee);
        if let Some(closure) = closure {
            let module_id = closure.module_id;
            let index = closure.function_index;
            let upvalues = closure.upvalues.clone();
            // 绑定方法：接收者作为隐式首参 `自己`，置于显式实参之前。
            let args = match &closure.receiver {
                Some(receiver) => {
                    let mut full = Vec::with_capacity(args.len() + 1);
                    full.push(receiver.clone());
                    full.extend(args);
                    full
                }
                None => args,
            };
            drop(closure);
            // 建帧后由 execute 主循环的后续迭代驱动，不递归执行。
            self.enter_call_frame(module_id, index, upvalues, args)?;
            return Ok(());
        }
        match callee {
            Object::Class(class) => self.construct_instance(&class, args),
            Object::Builtin(builtin) => self.invoke_builtin(&builtin, args),
            other => Err(VmError::new(format!("值不可调用：{}", other.kind()))),
        }
    }

    /// `类名(实参…)` 构造：先建零值实例，若模型定义了 `初始化` 方法则绑定接收者后调用。
    fn construct_instance(
        &mut self,
        class: &Rc<fan_object::Class>,
        args: Vec<Object>,
    ) -> VmResult<()> {
        let inst = self.new_zero_instance(class)?;
        let init_target = self
            .method_tables
            .borrow()
            .method
            .get(&(class.name.clone(), "初始化".to_string()))
            .cloned();
        if let Some(target) = init_target {
            let (module_id, fn_index) = (target.module_id, target.fn_index);
            let upvalues = self.resolve_method_upvalues(&target)?;
            let bound = self.functions.borrow_mut().make_bound_method(
                module_id,
                fn_index,
                "初始化",
                Object::Instance(Rc::clone(&inst)),
                upvalues,
            );
            // 绑定方法调用：接收者已内置，这里只传显式实参。
            let closure = self
                .functions
                .borrow()
                .lookup(&bound)
                .expect("刚登记的构造绑定闭包可查");
            let upvalues = closure.upvalues.clone();
            drop(closure);
            // 建帧后同步驱动到帧深度回落：初始化方法必须整体跑完，再由函数末尾压入实例。
            let target = self.frames.len();
            self.enter_call_frame(module_id, fn_index, upvalues, {
                let mut full = Vec::with_capacity(args.len() + 1);
                full.push(Object::Instance(Rc::clone(&inst)));
                full.extend(args);
                full
            })?;
            self.run_to_depth(target)?;
        } else if !args.is_empty() {
            return Err(VmError::new(format!(
                "模型 {} 没有 初始化 方法，不应传参",
                class.name
            )));
        }
        self.stack.push(Object::Instance(inst));
        Ok(())
    }

    /// 执行原生调用，并在并发原生返回 YIELD 哨兵时建立恢复续体。
    ///
    /// 集中在此处建立续体，使 `CallNative` 与 `CallNativeMarked`（展开实参）两条路径
    /// 都能正确挂起/恢复。两种恢复模型：
    ///
    /// - **一次性交付**（`reenter=false`，发送/读取/单任务等待等）：`resume_ip` 指向整条
    ///   调用指令之后，唤醒方把最终结果/错误写入续体，恢复时压值并跳过原生、不重跑。
    /// - **重入扫描**（`reenter=true`，仅任务组 `等待全部`）：`call_ip` 指向 CallNative
    ///   指令本身，续体不携带任何值栈交付；唤醒仅为「重新扫描」信号，恢复时把 ip 移回
    ///   指令起点重新执行原生（实参仍在值栈上），由其自行重扫并在全部终结时压入唯一结果。
    fn call_native_resumable(
        &mut self,
        name: &str,
        argc: usize,
        resume_ip: usize,
        reenter: bool,
    ) -> VmResult<()> {
        match self.call_native(name, argc) {
            Err(e) if e.message == YIELD_SENTINEL => {
                if reenter {
                    // 重入模型：ip 回到调用指令起点，无值/错误交付，唤醒后整体重跑原生。
                    self.pending_resume = Some(crate::scheduler::PendingResume {
                        resume_ip,
                        value: None,
                        error: None,
                    });
                } else {
                    // 一次性交付：默认 Nil 维持零返回值原语的栈平衡；有返回值者由唤醒方覆写。
                    self.pending_resume = Some(crate::scheduler::PendingResume {
                        resume_ip,
                        value: Some(Object::Nil),
                        error: None,
                    });
                }
                Err(e)
            }
            // 可恢复原生错误：转成带码规范错误对象送入崩溃轨，可被 稍后/恢复 接管。
            Err(e) if e.recoverable => {
                self.raise_recoverable_native(e)?;
                Ok(())
            }
            other => other,
        }
    }

    /// 把标记为可恢复的原生 `VmError` 转成一等错误值并送入崩溃轨：
    /// 构造带错误码与当前调用栈的 `Object::Error` 写入 `pending_throw`，再走与
    /// `崩溃了` 完全相同的逐帧展开，使外层 `稍后/恢复` 能接管；无 `恢复` 时由
    /// THROW 哨兵路径按未恢复崩溃终止。不可恢复错误不经过这里，仍直接冒泡。
    ///
    /// 返回 `VmResult<Object>` 以同时适配 `VmResult<()>`（调用处 `?` 丢弃）与
    /// 事件循环的 `VmResult<Object>` 两类上下文；成功路径实际借哨兵提前返回，不会产出正常值。
    fn raise_recoverable_native(&mut self, err: VmError) -> VmResult<Object> {
        let mut value = fan_object::ErrorValue::new(err.message);
        if let Some(code) = err.code {
            value = value.with_code(code);
        }
        let stack = self.runtime.borrow().stack();
        if !stack.is_empty() {
            value.stack = stack;
        }
        self.pending_throw = Some(Object::Error(Rc::new(RefCell::new(value))));
        self.unwind_throw()?;
        // 正常情况下 unwind_throw 要么被某帧 恢复 接管（返回 Ok），要么透传 THROW 哨兵。
        // 被接管时返回 Nil 占位，调用方所在语句位会照常消费/忽略。
        Ok(Object::Nil)
    }

    /// 死锁检测点专用：`context_switch(false)` 已把当前 fiber 态换出到资源表、清空 VM
    /// 工作副本（frames 为空），直接 `unwind_throw` 无帧可展。这里先把当前 fiber 载回 VM，
    /// 再按可恢复错误送入崩溃轨，使其帧上登记的 `稍后/恢复` 能正常接管。
    ///
    /// 返回 `Ok(true)` 表示错误已被某帧 `恢复()` 接管——调用方（事件循环）应 `continue`
    /// 重新驱动当前 fiber 续跑；`Ok(false)` 表示无人恢复，已透传 THROW 哨兵，由既有收口处理。
    fn reload_current_and_raise(&mut self, err: VmError) -> VmResult<bool> {
        let current_id = self.scheduler.current();
        if let Some(current_id) = current_id {
            if let Ok(resource) = self.resources.get_mut(current_id) {
                if let Ok(fiber_ref) = resource.as_fiber_mut() {
                    // 取走真实执行态，原位留空占位（其 id 已在等待集，不会被调度）。
                    let fiber = std::mem::replace(
                        fiber_ref,
                        crate::scheduler::Fiber::new(
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                        ),
                    );
                    self.load_fiber(fiber);
                }
            }
        }
        let mut value = fan_object::ErrorValue::new(err.message);
        if let Some(code) = err.code {
            value = value.with_code(code);
        }
        let stack = self.runtime.borrow().stack();
        if !stack.is_empty() {
            value.stack = stack;
        }
        self.pending_throw = Some(Object::Error(Rc::new(RefCell::new(value))));
        let caught = self.unwind_throw_caught()?;
        if caught {
            // 被 恢复() 接管：当前 fiber 将在事件循环下一轮续跑，须把它从死锁等待集
            // 移除并恢复 Running，否则主流程收尾的 waiting_count 检查会再次误判死锁。
            if let Some(id) = current_id {
                self.scheduler.remove_waiting(id);
            }
        }
        Ok(caught)
    }

    /// 与 `unwind_throw` 相同的逐帧展开，但返回本 fiber 是否有某帧 `恢复()` 接管了抛出，
    /// 供事件循环在「栈外触发」的可恢复错误（如死锁）后决定续跑还是收口。
    fn unwind_throw_caught(&mut self) -> VmResult<bool> {
        let floor = if self.in_fiber_event_loop && self.drive_floor == 0 {
            1
        } else {
            self.drive_floor
        };
        while self.frames.len() > floor {
            let caught = self.exit_call_frame(Object::Nil, true)?;
            if caught {
                return Ok(true);
            }
        }
        // 展开到驱动边界仍无人接管：透传哨兵，交事件循环既有的 THROW 分支收口。
        Err(VmError::new(THROW_SENTINEL))
    }

    /// 把一路无人 `恢复` 的 THROW 哨兵转成对外的「未恢复的崩溃」错误。
    /// 若抛出的是带码错误对象，保留其错误码（如可恢复原生错误的码），便于顶层
    /// 与测试运行器按码判别；消息仍保持 `未恢复的崩溃：...` 的既有口径。
    fn uncaught_throw_error(thrown: &Object) -> VmError {
        let mut err = VmError::new(format!("未恢复的崩溃：{}", thrown.inspect()));
        if let Object::Error(cell) = thrown {
            let code = cell.borrow().code.clone();
            if !code.is_empty() {
                err = err.with_code(code);
            }
        }
        err
    }

    fn call_native(&mut self, name: &str, argc: usize) -> VmResult<()> {
        // 并发原生需要访问 fiber/资源表并能 yield，无法放进只拿到 Runtime 的内建闭包，
        // 故在 VM 层拦截 go* 契约，转交调度器实现。
        if name.starts_with("go") && self.dispatch_concurrency_native(name, argc)? {
            return Ok(());
        }
        let args = self.pop_args(argc)?;
        let builtin = self
            .resolve_native(name)
            .ok_or_else(|| VmError::new(format!("未定义的内建函数：{name}")))?;
        self.invoke_builtin(&builtin, args)
    }

    /// 解析原生内建：先按完整 spec（如 `tag.tagRegisterHandler`），未命中再按点号后的
    /// 短名回退（对齐 tree 的 bind_native：ext 内建以短名登记）。
    fn resolve_native(&self, name: &str) -> Option<Rc<Builtin>> {
        let runtime = self.runtime.borrow();
        if let Some(found) = runtime.lookup_native(name) {
            return Some(found);
        }
        name.rsplit_once('.')
            .and_then(|(_, short)| runtime.lookup_native(short))
    }

    fn invoke_builtin(&mut self, builtin: &Rc<Builtin>, args: Vec<Object>) -> VmResult<()> {
        builtin.check_arity(args.len()).map_err(VmError::new)?;
        let func = builtin.func.clone();
        let values = if builtin.name == "ffi.call" {
            // 与 tree 引擎同理：ffi.call 进入 C 栈并可能经静态跳板重入凡函数，
            // 不能跨调用持有 Runtime 的 RefMut，否则重入层的短时借用会 panic。
            // FFI 原生不解引用传入的 &mut Runtime（状态在线程局部注册表），这里仅
            // 给一个由 Rc 保活的裸地址占位；作用域内不持有任何 RefCell 借用。
            let _frame = fan_object::enter_native_frame();
            let ptr: *mut fan_object::Runtime =
                Rc::as_ptr(&self.runtime) as *mut fan_object::Runtime;
            // SAFETY: runtime 在本次同步调用窗口内由 Rc 保活；当前无活跃 RefMut，
            // FFI 原生不解引用该 &mut，故不与重入层的合法借用冲突。
            unsafe { func(&mut *ptr, args) }
                .map_err(|e| VmError::new(format!("内建 {} 调用失败：{e}", builtin.name)))?
        } else {
            func(&mut self.runtime.borrow_mut(), args)
                .map_err(|e| VmError::new(format!("内建 {} 调用失败：{e}", builtin.name)))?
        };
        self.push_call_result(values);
        Ok(())
    }

    /// 执行分段（mixfix）函数调用：按实参运行时类型重建签名，在 mixfix 分派表
    /// 中精确查找目标字节码函数，与树遍历求值器的重载分派行为对齐。
    fn call_mixfix(&mut self, module_id: ModuleId, info_index: usize, argc: usize) -> VmResult<()> {
        let args = self.pop_args(argc)?;
        let info = {
            let modules = self.modules.borrow();
            let module = modules
                .get(&module_id)
                .ok_or_else(|| VmError::new("MixfixCall 时找不到当前模块"))?;
            module
                .mixfix_calls
                .get(info_index)
                .cloned()
                .ok_or_else(|| VmError::new("MixfixCall 引用了不存在的分段调用信息"))?
        };
        let signature = Self::build_mixfix_signature(&info, &args);
        let target = self
            .mixfix_registry
            .borrow()
            .get(&(info.root.clone(), signature.clone()))
            .cloned();
        let Some(target) = target else {
            return Err(VmError::new(format!("找不到匹配的分段函数：{signature}")));
        };
        let target_module = target.module_id;
        let fn_index = target.fn_index;
        // 优先用 MakeClosure 时捕获并随共享表持久化的 upvalue（跨模块调用时被导入
        // 模块的入口帧已弹出，只有这条路径可解析兄弟顶层名）；同模块前置引用等尚未
        // 产生闭包的场景，回退到按当前栈上模块入口帧解析。
        let upvalues = match target.closure {
            Some(closure) => closure.upvalues.clone(),
            None => self.build_method_upvalues(target_module, fn_index)?,
        };
        // 主调用路径：建帧后由 execute 主循环的后续迭代驱动，不递归执行。
        self.enter_call_frame(target_module, fn_index, upvalues, args)?;
        Ok(())
    }

    /// 按调用实参的运行时类型重建分段函数签名，与 fan-eval 的
    /// `build_runtime_mixfix_signature` 产出同构。
    fn build_mixfix_signature(info: &MixfixChunk, args: &[Object]) -> String {
        let mut out = String::new();
        let mut index = 0usize;
        for (seg_index, segment) in info.segments.iter().enumerate() {
            out.push_str(&info.connectors[seg_index]);
            out.push_str(segment);
            out.push('(');
            let group_size = info.group_sizes[seg_index];
            for offset in 0..group_size {
                if offset > 0 {
                    out.push_str(", ");
                }
                if let Some(value) = args.get(index + offset) {
                    out.push_str(&Self::mixfix_type_label(value));
                }
            }
            out.push(')');
            index += group_size;
        }
        out
    }

    /// 分段签名使用的运行时类型标签：命名类型取类名，基本类型取中文显示名，
    /// 与树遍历求值器的 `mixfix_type_label` 对齐。
    fn mixfix_type_label(value: &Object) -> String {
        match value.unwrap_named() {
            Object::Instance(inst) => inst.class.name.clone(),
            other => {
                let kind = fan_object::runtime_type_name(&other);
                match fan_object::kind_display_name(kind) {
                    "未知" => kind.to_string(),
                    name => name.to_string(),
                }
            }
        }
    }

    /// 建立一个字节码函数调用帧（不执行）。
    ///
    /// 帧循环化改造后，调用不再递归进入 [`Vm::execute`]：本函数只完成实参校验、
    /// 局部槽与操作数栈基址登记、帧压栈与 Runtime 函数帧追踪，真正的函数体由
    /// `execute` 单层循环在后续迭代中取指执行；帧退出统一走 [`Vm::exit_call_frame`]。
    /// 返回值为 `(局部槽基址, 函数名)`，供帧退出时核对。
    fn enter_call_frame(
        &mut self,
        module_id: ModuleId,
        index: u16,
        upvalues: Vec<Upvalue>,
        args: Vec<Object>,
    ) -> VmResult<()> {
        let module = self.module_chunk(module_id)?;
        let func = &module.functions[index as usize];
        let fixed = func.arity.fixed;
        let variadic = func.arity.variadic;
        let min_required = fixed - func.arity.optional;
        let name = func.name.clone();
        if args.len() < min_required {
            return Err(VmError::new(format!(
                "函数 {name} 需要至少 {min_required} 个参数，实际 {} 个",
                args.len()
            )));
        }
        if !variadic && args.len() > fixed {
            return Err(VmError::new(format!(
                "函数 {name} 最多接受 {fixed} 个参数，实际 {} 个",
                args.len()
            )));
        }
        let base = self.slots.len();
        // 固定参数槽：有实参取实参，缺省先填空，函数序言再按默认值回填。
        for idx in 0..fixed {
            let value = args.get(idx).cloned().unwrap_or(Object::Nil);
            self.slots.push(value);
        }
        // 可变参数末槽：把超出固定参数的实参收束为数组（无多余则空数组）。
        if variadic {
            let rest = if args.len() > fixed {
                args[fixed..].to_vec()
            } else {
                Vec::new()
            };
            self.slots.push(Object::array(rest));
        }
        // 此刻实参已从操作数栈弹出，栈顶之上只剩调用方的中间操作数（如
        // `1 加 f(...)` 里先压入的 `1`）。记下该长度作为本帧操作数栈基址，
        // 函数返回时截断回此点再压返回值，避免本帧临时压栈污染调用方栈布局。
        let stack_base = self.stack.len();
        let mut frame = Frame::function(module_id, index, base, stack_base, args.len());
        // 闭包携带的 upvalue 作为本帧 upvalue 槽的前缀，Load/StoreUpvalue 按索引访问。
        // 这些句柄来自外层，abs_pos 用哨兵标记，帧退出时不做关闭处理。
        frame.open_upvalues = upvalues.into_iter().map(|up| (usize::MAX, up)).collect();
        if self.frames.len() >= MAX_FRAME_DEPTH {
            // 已压入的局部槽回滚，保持栈平衡。
            self.slots.truncate(base);
            return Err(VmError::new(format!(
                "函数调用嵌套超过最大深度 {MAX_FRAME_DEPTH}"
            )));
        }
        self.frames.push(frame);
        // 同步向 Runtime 压入函数帧，使 `崩溃了` 构造的规范错误能携带调用栈
        // （对齐树遍历求值器 eval_call 的 push_fn/pop_fn）。位置暂用默认值：
        // 字节码仅有字节偏移、无偏移→源码行映射，函数名追踪已满足错误栈语义。
        self.runtime
            .borrow_mut()
            .push_fn(name, fan_ast::Position::default());
        Ok(())
    }

    /// `Spawn(argc)`：派生一个新 fiber 执行栈顶字节码闭包，立即返回任务句柄。
    ///
    /// 栈布局与 `Call` 一致：实参顺序入栈、栈顶为可调用对象。阶段 A 仅支持派生
    /// 字节码闭包（内建/模型构造无独立挂起语义，报规范错误）。新 fiber 建好后入
    /// 就绪队尾，**不切换当前执行流**；当前 fiber 继续执行，任务句柄压在其值栈上。
    fn spawn_fiber(&mut self, argc: usize) -> VmResult<()> {
        let callee = self
            .stack
            .pop()
            .ok_or_else(|| VmError::new("Spawn 时缺少可调用对象"))?;
        let args = self.pop_args(argc)?;
        let closure = self.functions.borrow().lookup(&callee);
        let Some(closure) = closure else {
            return Err(VmError::new(format!(
                "启动 仅支持派生凡语言函数，实际为 {}（内建/模型构造暂不支持）",
                callee.kind()
            )));
        };
        let module_id = closure.module_id;
        let index = closure.function_index;
        let upvalues = closure.upvalues.clone();
        let receiver = closure.receiver.clone();
        drop(closure);
        let args = match receiver {
            Some(recv) => {
                let mut full = Vec::with_capacity(args.len() + 1);
                full.push(recv);
                full.extend(args);
                full
            }
            None => args,
        };

        // 在一套全新的独立执行态上建入口帧（不触碰当前 fiber 的 frames/stack/slots，
        // 也不向共享 Runtime 压函数帧——fiber 的调用栈在其自身帧链里追踪）。
        let (frames, slots) = self.build_fiber_entry(module_id, index, upvalues, args)?;
        let fiber = Fiber::new(frames, Vec::new(), slots, Vec::new());

        let handle = HandleValue::new(HandleKind::Task);
        let id = handle.id();
        self.resources.insert_fiber(id, fiber);
        self.scheduler.enqueue_ready(id);
        // 任务句柄压回当前 fiber 值栈，作为 `启动 f(...)` 表达式的结果。
        self.stack.push(Object::Handle(Rc::new(handle)));
        Ok(())
    }

    /// 在独立的空槽区/帧链上构造一个 fiber 入口函数帧（复用实参校验与槽位布局，
    /// 但不操作 `self.frames`/`self.slots`，也不触碰 Runtime 调用栈）。
    fn build_fiber_entry(
        &self,
        module_id: ModuleId,
        index: u16,
        upvalues: Vec<Upvalue>,
        args: Vec<Object>,
    ) -> VmResult<(Vec<Frame>, Vec<Object>)> {
        let module = self.module_chunk(module_id)?;
        let func = &module.functions[index as usize];
        let fixed = func.arity.fixed;
        let variadic = func.arity.variadic;
        let min_required = fixed - func.arity.optional;
        let name = func.name.clone();
        if args.len() < min_required {
            return Err(VmError::new(format!(
                "函数 {name} 需要至少 {min_required} 个参数，实际 {} 个",
                args.len()
            )));
        }
        if !variadic && args.len() > fixed {
            return Err(VmError::new(format!(
                "函数 {name} 最多接受 {fixed} 个参数，实际 {} 个",
                args.len()
            )));
        }
        let mut slots: Vec<Object> = Vec::new();
        for idx in 0..fixed {
            slots.push(args.get(idx).cloned().unwrap_or(Object::Nil));
        }
        if variadic {
            let rest = if args.len() > fixed {
                args[fixed..].to_vec()
            } else {
                Vec::new()
            };
            slots.push(Object::array(rest));
        }
        let mut frame = Frame::function(module_id, index, 0, 0, args.len());
        frame.open_upvalues = upvalues.into_iter().map(|up| (usize::MAX, up)).collect();
        Ok((vec![frame], slots))
    }

    /// 把 VM 当前每协程私有执行态打包为一个 Fiber（不动共享资源）。
    fn snapshot_current(&mut self, state: FiberState) -> Fiber {
        Fiber {
            state,
            frames: std::mem::take(&mut self.frames),
            stack: std::mem::take(&mut self.stack),
            slots: std::mem::take(&mut self.slots),
            marks: std::mem::take(&mut self.marks),
            pending_throw: self.pending_throw.take(),
            drive_floor: self.drive_floor,
            result: None,
            error: None,
            resume: self.pending_resume.take(),
            wait_all: self.wait_all_state.take(),
            select: self.select_state.take(),
        }
    }

    /// 用给定 Fiber 的执行态覆盖 VM 当前工作副本（共享资源不参与交换）。
    ///
    /// 若该 fiber 带恢复续体，先按交付压值，并把帧 ip 移到恢复点；若续体携带错误交付，
    /// 返回 `Some(错误对象)`，由调用方按标准 THROW 哨兵路径触发栈展开。
    fn load_fiber(&mut self, mut fiber: Fiber) -> Option<Object> {
        let mut resume_error = None;
        if let Some(resume) = fiber.resume.take() {
            if let Some(value) = resume.value {
                fiber.stack.push(value);
            }
            if let Some(frame) = fiber.frames.last_mut() {
                frame.ip = resume.resume_ip;
            }
            resume_error = resume.error;
        }
        self.frames = std::mem::take(&mut fiber.frames);
        self.stack = std::mem::take(&mut fiber.stack);
        self.slots = std::mem::take(&mut fiber.slots);
        self.marks = std::mem::take(&mut fiber.marks);
        self.pending_throw = fiber.pending_throw.take();
        self.drive_floor = fiber.drive_floor;
        self.wait_all_state = fiber.wait_all.take();
        self.select_state = fiber.select.take();
        resume_error
    }

    /// 载入一个就绪 fiber，并在其恢复续体带错误交付时改抛 THROW 哨兵（走标准栈展开）。
    fn load_fiber_and_raise(&mut self, fiber: Fiber) -> VmResult<()> {
        if let Some(err) = self.load_fiber(fiber) {
            self.pending_throw = Some(err);
            return Err(VmError::new(THROW_SENTINEL));
        }
        Ok(())
    }

    /// 把当前 fiber 的执行态保存回其资源位，并切入下一个就绪 fiber。
    ///
    /// `out_state` 为当前 fiber 换出时的状态（Waiting 或 Ready）。返回是否成功
    /// 切换；无就绪 fiber 时返回 false（调用方据此做死锁判定），此时当前态已写回。
    fn context_switch(&mut self, out_state: FiberState) -> VmResult<bool> {
        let current_id = self
            .scheduler
            .current()
            .ok_or_else(|| VmError::new("上下文切换时缺少当前 fiber"))?;
        let Some(next_id) = self.scheduler.pop_ready() else {
            // 无就绪者：当前态保持在 VM（仍登记于资源位的旧副本将被下面覆盖刷新）。
            // 先把当前态刷新回资源表，保证后续唤醒能取到最新帧/栈。
            let snapshot = self.snapshot_current(out_state);
            self.resources.insert_fiber(current_id, snapshot);
            return Ok(false);
        };

        // 1) 保存当前态到它的资源位。
        let outgoing = self.snapshot_current(out_state);
        self.resources.insert_fiber(current_id, outgoing);

        // 2) 取出下一个 fiber 的态并载入 VM。
        let incoming = {
            let res = self.resources.get_mut(next_id).map_err(VmError::new)?;
            match res {
                crate::scheduler::Resource::Fiber(f) => crate::scheduler::take_fiber(f),
                crate::scheduler::Resource::Chan(_) => {
                    return Err(VmError::new(format!("就绪项 {next_id} 是管道而非任务")))
                }
            }
        };
        self.load_fiber_and_raise(incoming)?;
        self.scheduler.set_current(next_id);
        if let crate::scheduler::Resource::Fiber(f) =
            self.resources.get_mut(next_id).map_err(VmError::new)?
        {
            f.state = FiberState::Running;
        }
        Ok(true)
    }

    /// 事件循环：驱动当前（主）fiber 及所有派生 fiber 直到全部终结，期间处理让出/唤醒。
    ///
    /// 进入时 VM 持有主 fiber 的执行态（已 push 入口帧），调度器 current 为主 fiber id。
    /// 正常返回后主 fiber 态已换回 VM，返回主 fiber 入口结果；yield 哨兵由本循环消化。
    fn run_fiber_event_loop(&mut self) -> VmResult<Object> {
        // 标记事件循环模式：handle_frame_return 据此把单函数帧返回识别为 fiber 结束。
        let prev = self.in_fiber_event_loop;
        self.in_fiber_event_loop = true;
        let outcome = self.run_fiber_event_loop_inner();
        self.in_fiber_event_loop = prev;
        outcome
    }

    fn run_fiber_event_loop_inner(&mut self) -> VmResult<Object> {
        let mut main_result = Object::Nil;
        loop {
            // 驱动当前 fiber 直到它终结或让出（yield 哨兵）。
            match self.execute() {
                Ok(value) => {
                    // 当前 fiber 的入口帧 Halt（仅主模块入口走此路径）：正常结束。
                    if self.scheduler.current() == Some(MAIN_FIBER_ID) {
                        main_result = value.clone();
                    }
                    self.finish_current_fiber_with(Ok(value))?;
                }
                Err(e) if e.message == YIELD_SENTINEL => {
                    // 让出点：等待登记已在触发指令里完成，这里切换到下一个就绪 fiber。
                    let switched = self.context_switch(FiberState::Waiting)?;
                    if !switched {
                        // 就绪空且仍有等待者 → 死锁；否则说明所有 fiber 已终结。
                        if self.scheduler.has_pending() {
                            // 死锁是可恢复的协程域运行状况：先载回已换出的当前 fiber，
                            // 再转入崩溃轨。被某帧 稍后/恢复 接管则继续驱动当前 fiber 续跑；
                            // 无人恢复时透传 THROW 哨兵，由本循环既有 THROW 分支收口。
                            let recovered = self.reload_current_and_raise(
                                VmError::new(
                                    "所有协程均阻塞：无就绪协程但仍有协程在等待（可能死锁）",
                                )
                                .with_code(fan_object::DEADLOCK)
                                .recoverable(),
                            )?;
                            if recovered {
                                continue;
                            }
                            return Err(VmError::new(THROW_SENTINEL));
                        }
                        break;
                    }
                }
                Err(e) if e.message == FIBER_DONE_SENTINEL => {
                    // 当前 fiber 入口帧正常返回：用暂存结果终结它。
                    let result = self.fiber_result.take().unwrap_or(Object::Nil);
                    self.finish_current_fiber_with(Ok(result))?;
                }
                Err(e) if e.message == THROW_SENTINEL => {
                    // 当前 fiber 崩溃且未恢复。
                    let thrown = self.pending_throw.clone().unwrap_or(Object::Nil);
                    if self.scheduler.current() == Some(MAIN_FIBER_ID) {
                        // 主 fiber 的未恢复错误：保留 pending_throw 与哨兵，直接透出，
                        // 由 run_module 转成对外的「未恢复的崩溃」规范错误（保持原语义）。
                        self.pending_throw = Some(thrown);
                        return Err(VmError::new(THROW_SENTINEL));
                    }
                    // 派生 fiber：记录失败并终结，错误在其被 等待 时传播，不影响其他 fiber。
                    self.pending_throw = None;
                    self.finish_current_fiber_with(Err(thrown))?;
                }
                Err(e) => return Err(e),
            }

            // 主 fiber 自身入口帧 Halt 终结（finish_current_fiber_with 已 clear_current）：
            // 此时若仍有未收集的派生 fiber，继续调度；全部终结后退出。
            if self.scheduler.current().is_none() {
                if self.scheduler.has_pending() {
                    // 主 fiber 已结束但还有派生 fiber：取下一个继续跑。
                    if let Some(next_id) = self.scheduler.pop_ready() {
                        let incoming = {
                            let res = self.resources.get_mut(next_id).map_err(VmError::new)?;
                            match res {
                                crate::scheduler::Resource::Fiber(f) => {
                                    crate::scheduler::take_fiber(f)
                                }
                                crate::scheduler::Resource::Chan(_) => {
                                    return Err(VmError::new(format!(
                                        "就绪项 {next_id} 是管道而非任务"
                                    )))
                                }
                            }
                        };
                        self.load_fiber_and_raise(incoming)?;
                        self.scheduler.set_current(next_id);
                        continue;
                    }
                    if self.scheduler.waiting_count() > 0 {
                        let recovered = self.reload_current_and_raise(
                            VmError::new(
                                "所有协程均阻塞：主流程结束但仍有协程在等待（可能死锁或未等待任务）",
                            )
                            .with_code(fan_object::DEADLOCK)
                            .recoverable(),
                        )?;
                        if recovered {
                            continue;
                        }
                        return Err(VmError::new(THROW_SENTINEL));
                    }
                }
                break;
            }
        }
        Ok(main_result)
    }

    /// 终结当前 fiber：`outcome` 为 Ok(返回值) 或 Err(错误对象)。记录到资源位，
    /// 若它是主 fiber 则把态留在 VM，否则切换到下一个就绪 fiber（无则换回主 fiber）。
    fn finish_current_fiber_with(&mut self, outcome: Result<Object, Object>) -> VmResult<()> {
        let current_id = self
            .scheduler
            .current()
            .ok_or_else(|| VmError::new("终结 fiber 时缺少当前 fiber"))?;
        let (state, result, error) = match outcome {
            Ok(value) => (FiberState::Done, Some(value), None),
            Err(err) => (FiberState::Failed, None, Some(err)),
        };
        // 先取出要交付给等待者的值/错误（fiber 随后被 take 进资源表，不能再借用）。
        let wait_delivery: Option<Object> = match &state {
            FiberState::Done => result.clone(),
            _ => None,
        };
        let wait_error = error.clone();
        let mut fiber = self.snapshot_current(state);
        fiber.result = result;
        fiber.error = error;

        if current_id == MAIN_FIBER_ID {
            // 主 fiber：态直接载回 VM（含 pending_throw），不进资源表。
            // 主 fiber 不会作为任务被等待，其恢复续体不应带错误交付；忽略返回项即可。
            let _ = self.load_fiber(fiber);
            // 标记主 fiber 已终结：此后任何派生 fiber 收尾都不得再重载主态（资源位无有效帧链）。
            self.main_finished = true;
            // 主 fiber 句柄不对外，直接结束调度。
            self.scheduler.clear_current();
            return Ok(());
        }

        // 派生 fiber：登记终结态，唤醒所有等待它结束的 fiber。
        self.resources.insert_fiber(current_id, fiber);
        self.scheduler.remove_waiting(current_id);
        // 经恢复续体把结果/错误交付给每个 Task 等待者（FIFO）。
        // - 单任务 等待（Task）：由 finisher 直接交付结果或错误。
        // - 任务组 等待全部（TaskGroup）：仅信号唤醒、不做值栈交付；等待全部 重入后自行
        //   重新扫描全部任务，失败任务会在汇聚阶段被检出并在此处统一传播（不静默吞错）。
        while let Some(waker) = self.scheduler.take_waiter(WaitCause::Task(current_id)) {
            match &state {
                FiberState::Done => {
                    self.wake_fiber(waker, wait_delivery.clone().unwrap_or(Object::Nil))?;
                }
                _ => {
                    // 失败任务：给等待者的恢复续体登记一个错误交付，恢复时改抛规范错误。
                    let err = wait_error.clone().unwrap_or(Object::Nil);
                    self.wake_fiber_with_error(waker, err)?;
                }
            }
        }
        while let Some(waker) = self.scheduler.take_waiter(WaitCause::TaskGroup(current_id)) {
            self.wake_fiber_signal(waker)?;
        }

        // 切入下一个就绪 fiber；若无则换回主 fiber（主态存于 MAIN_FIBER_ID 资源位）。
        match self.scheduler.pop_ready() {
            Some(next_id) => {
                let incoming = {
                    let res = self.resources.get_mut(next_id).map_err(VmError::new)?;
                    match res {
                        crate::scheduler::Resource::Fiber(f) => crate::scheduler::take_fiber(f),
                        crate::scheduler::Resource::Chan(_) => {
                            return Err(VmError::new(format!("就绪项 {next_id} 是管道而非任务")))
                        }
                    }
                };
                self.load_fiber_and_raise(incoming)?;
                self.scheduler.set_current(next_id);
                if let crate::scheduler::Resource::Fiber(f) =
                    self.resources.get_mut(next_id).map_err(VmError::new)?
                {
                    f.state = FiberState::Running;
                }
            }
            None => {
                if self.main_finished {
                    // 主 fiber 已在入口帧 Halt 终结（其态只留在 VM、资源位无有效帧链）。
                    // 此时本派生 fiber 是最后一个就绪者：清空 current，由事件循环的
                    // post-match 收尾逻辑判定是否退出/死锁，绝不能再 take_fiber(主) 重载空帧。
                    self.scheduler.clear_current();
                    return Ok(());
                }
                // 主 fiber 仍在运行（此前 park 换出）：换回主 fiber 态继续驱动主模块剩余语句。
                let main_in = {
                    let res = self
                        .resources
                        .get_mut(MAIN_FIBER_ID)
                        .map_err(VmError::new)?;
                    match res {
                        crate::scheduler::Resource::Fiber(f) => crate::scheduler::take_fiber(f),
                        crate::scheduler::Resource::Chan(_) => {
                            return Err(VmError::new("主 fiber 资源位类型错误"))
                        }
                    }
                };
                self.load_fiber_and_raise(main_in)?;
                // 换回主 fiber 后保持其 current 身份，使事件循环继续驱动主模块剩余语句；
                // 主 fiber 自身在入口帧 Halt 时才经 MAIN_FIBER_ID 分支 clear_current。
                self.scheduler.set_current(MAIN_FIBER_ID);
            }
        }
        Ok(())
    }

    /// 重入型并发原生：挂起后恢复点指回调用指令、续体不做值栈交付，唤醒后整条原生带
    /// 实参从头重扫。用于需要「检查→挂起→被信号唤醒→再检查」循环的多路/汇聚原语。
    fn is_reenter_native(name: &str) -> bool {
        matches!(name, "goTaskWaitAll" | "goSelect")
    }

    /// 分派 `go*` 并发原生。返回 true 表示已处理；false 表示不是并发契约（交回常规内建）。
    ///
    /// 命名分层：凡语表层经 SDK 用中文函数包装，括号内英文契约名固定走这里，
    /// 与宿主通信的一层一律英文（goChanNew/goChanSend/...）。
    fn dispatch_concurrency_native(&mut self, name: &str, argc: usize) -> VmResult<bool> {
        match name {
            "goChanNew" => self.go_chan_new(argc).map(|_| true),
            "goChanSend" => self.go_chan_send(argc).map(|_| true),
            "goChanRecv" => self.go_chan_recv(argc).map(|_| true),
            "goChanClose" => self.go_chan_close(argc).map(|_| true),
            "goChanLen" => self.go_chan_len(argc).map(|_| true),
            "goChanCap" => self.go_chan_cap(argc).map(|_| true),
            "goTaskWait" => self.go_task_wait(argc).map(|_| true),
            "goTaskWaitAll" => self.go_task_wait_all(argc).map(|_| true),
            "goSelect" => self.go_select(argc).map(|_| true),
            _ => Ok(false),
        }
    }

    /// 从句柄参数取管道资源 id，并校验种类。
    fn channel_id_of(value: &Object) -> VmResult<u64> {
        match value {
            Object::Handle(h) if h.kind() == HandleKind::Channel => Ok(h.id()),
            other => Err(VmError::new(format!(
                "管道操作期望管道句柄，实际为 {}",
                other.kind()
            ))),
        }
    }

    /// 当前 fiber 的句柄 id，主 fiber 映射为 [`MAIN_FIBER_ID`]。
    ///
    /// 主 fiber 与派生 fiber 都可执行管道收发/任务等待：条件不满足时统一挂起，
    /// 由事件循环切换到其它就绪 fiber，唤醒后按恢复续体从挂起原生之后继续。
    fn require_fiber_id(&self) -> VmResult<u64> {
        self.scheduler
            .current()
            .ok_or_else(|| VmError::new("并发原语执行时缺少当前 fiber"))
    }

    /// 把当前 fiber 挂起到指定等待条件并返回 YIELD 哨兵。
    ///
    /// 恢复续体（恢复 ip）已在 `CallNative` 分派处写入 `pending_resume`，其交付值
    /// 暂为空，由唤醒方在入队就绪前经 [`Vm::wake_fiber`] 填入。
    fn park_current(&mut self, cause: WaitCause) -> VmResult<()> {
        let fiber_id = self.require_fiber_id()?;
        self.scheduler.add_waiting(fiber_id, cause);
        // wait_all 进行态无需手工清理：context_switch 随后调用 snapshot_current，其内部
        // wait_all_state.take() 会把状态移入被换出的 Fiber、VM 字段留空。唤醒时 load_fiber
        // 再装回，故「字段为 Some ⇔ 唤醒重入」，全新调用必见到 None 并重新解析实参。
        Err(VmError::new(YIELD_SENTINEL))
    }

    /// 唤醒一个挂起 fiber：写入恢复交付值、移出等待集并加入就绪队尾（FIFO）。
    /// `value` 为该 fiber 恢复时压入值栈的结果；无返回值的原语传 `Object::Nil`。
    fn wake_fiber(&mut self, fiber_id: u64, value: Object) -> VmResult<()> {
        {
            let res = self.resources.get_mut(fiber_id).map_err(VmError::new)?;
            let fiber = res.as_fiber_mut().map_err(VmError::new)?;
            match fiber.resume.as_mut() {
                Some(resume) => resume.value = Some(value),
                None => return Err(VmError::new("唤醒的协程缺少恢复续体")),
            }
        }
        self.scheduler.remove_waiting(fiber_id);
        self.scheduler.enqueue_ready(fiber_id);
        Ok(())
    }

    /// 仅作「重新扫描」信号唤醒一个挂起 fiber，不写入任何值栈交付（也不抛错）。
    ///
    /// 用于任务组 `等待全部`：其恢复续体的 value/error 均保持 None，load_fiber 不压栈、
    /// 不改抛，fiber 从恢复点重入 goTaskWaitAll 自行重新扫描，最终由它压入唯一一个汇聚
    /// 结果，避免每次唤醒都在值栈泄漏交付值。续体必须已存在（park 时即建好）。
    fn wake_fiber_signal(&mut self, fiber_id: u64) -> VmResult<()> {
        {
            let res = self.resources.get_mut(fiber_id).map_err(VmError::new)?;
            let fiber = res.as_fiber_mut().map_err(VmError::new)?;
            if fiber.resume.is_none() {
                return Err(VmError::new("唤醒的协程缺少恢复续体"));
            }
        }
        self.scheduler.remove_waiting(fiber_id);
        self.scheduler.enqueue_ready(fiber_id);
        Ok(())
    }

    /// 唤醒一个挂起 fiber 并在恢复时改抛错误（用于等待的任务以未恢复错误结束）。
    fn wake_fiber_with_error(&mut self, fiber_id: u64, error: Object) -> VmResult<()> {
        {
            let res = self.resources.get_mut(fiber_id).map_err(VmError::new)?;
            let fiber = res.as_fiber_mut().map_err(VmError::new)?;
            match fiber.resume.as_mut() {
                Some(resume) => resume.error = Some(error),
                None => return Err(VmError::new("唤醒的协程缺少恢复续体")),
            }
        }
        self.scheduler.remove_waiting(fiber_id);
        self.scheduler.enqueue_ready(fiber_id);
        Ok(())
    }

    /// 通道可操作时唤醒一个等待 fiber，自动区分普通单通道等待与 `选择` 多路等待。
    ///
    /// `chan_id`/`op` 指明由哪个通道的读或写触发；`delivery` 是普通等待者的交付值
    ///（读取为 `(值, 真)` 元组、发送为 Nil；关闭路径为 Nil）。
    ///
    /// - 普通等待者：按既有约定把交付值写入恢复续体。
    /// - select 等待者：该 fiber 同时登记在多个通道。先据 `(chan_id, op)` 在其 select
    ///   状态里定位命中分支并记录结果，再撤销它在**所有**分支通道的 waiter 登记（避免
    ///   幽灵唤醒/重复触发），最后以纯信号唤醒；goSelect 重入后直接提交记录好的分支结果，
    ///   不再重扫（握手已在本唤醒路径完成，通道可能已恢复空态）。
    fn wake_channel_waiter(
        &mut self,
        fiber_id: u64,
        chan_id: u64,
        op: crate::scheduler::SelectOp,
        delivery: Object,
    ) -> VmResult<()> {
        if !self.resources.is_select_waiter(fiber_id) {
            return self.wake_fiber(fiber_id, delivery);
        }
        // 1) 定位命中分支并记录结果（读取出交付元组里的值/ok；发送/关闭为 Nil）。
        let outcome = match op {
            crate::scheduler::SelectOp::Recv => match delivery {
                Object::Tuple(items) if items.len() == 2 => {
                    let ok = matches!(items.get(1), Some(Object::Bool(true)));
                    (items.first().cloned().unwrap_or(Object::Nil), ok)
                }
                // 关闭广播等无显式元组的读取唤醒：返回关闭态 (Nil, 假)。
                _ => (Object::Nil, false),
            },
            crate::scheduler::SelectOp::Send => (Object::Nil, true),
        };
        let branch_index = {
            let res = self.resources.get_mut(fiber_id).map_err(VmError::new)?;
            let fiber = res.as_fiber_mut().map_err(VmError::new)?;
            let state = fiber
                .select
                .as_mut()
                .ok_or_else(|| VmError::new("select 等待者缺少选择状态"))?;
            let found = state
                .branches
                .iter()
                .position(|b| b.chan_id == chan_id && b.op == op);
            let index =
                found.ok_or_else(|| VmError::new("select 唤醒的通道/操作不在其分支列表中"))?;
            state.woken_branch = Some(index);
            state.woken_outcome = Some(outcome);
            let all_ids: Vec<u64> = state.branches.iter().map(|b| b.chan_id).collect();
            all_ids
        };
        // 2) 撤销该 fiber 在所有分支通道的 waiter 登记。
        for id in branch_index {
            if let Ok(crate::scheduler::Resource::Chan(ch)) = self.resources.get_mut(id) {
                ch.remove_waiter(fiber_id);
            }
        }
        // 3) 纯信号唤醒（重入 goSelect 读 select_state 里记录的结果）。
        self.wake_fiber_signal(fiber_id)
    }

    /// `goChanNew(capacity)`：创建管道，压入 Channel 句柄。
    fn go_chan_new(&mut self, argc: usize) -> VmResult<()> {
        let args = self.pop_args(argc)?;
        let capacity = match args.first() {
            Some(Object::Int(n)) if *n >= 0 => *n as usize,
            Some(Object::Nil) | None => 0,
            other => {
                return Err(VmError::new(format!(
                    "创建管道的容量需为非负整数，实际为 {}",
                    other
                        .map(|o| o.kind().to_string())
                        .unwrap_or_else(|| "空".to_string())
                )))
            }
        };
        let handle = HandleValue::new(HandleKind::Channel);
        let id = handle.id();
        self.resources
            .insert_channel(id, crate::scheduler::ChanInner::new(capacity));
        self.stack.push(Object::Handle(Rc::new(handle)));
        Ok(())
    }

    /// `goChanSend(chan, value)`：发送一个值，满/无读取方则挂起当前 fiber。
    fn go_chan_send(&mut self, argc: usize) -> VmResult<()> {
        let args = self.pop_args(argc)?;
        if args.len() != 2 {
            return Err(VmError::new(format!("发送 需要 2 个参数，实际 {argc} 个")));
        }
        let chan_id = Self::channel_id_of(&args[0])?;
        let value = args[1].clone();
        let fiber_id = self.require_fiber_id()?;

        // 先取管道容量与关闭态，决定走缓冲入队还是无缓冲会合。
        let (capacity, closed, has_recv_waiter) = {
            let chan = self
                .resources
                .get(chan_id)
                .map_err(VmError::new)?
                .as_channel()
                .map_err(VmError::new)?;
            (
                chan.capacity(),
                chan.is_closed(),
                chan.recv_waiter_count() > 0,
            )
        };
        if closed {
            return Err(VmError::new("向已关闭的管道发送数据")
                .with_code(fan_object::CHANNEL_CLOSED)
                .recoverable());
        }

        // 无缓冲管道（cap=0）且有等待读取方：同步会合——把值交给读取方并唤醒它，
        // 本发送方不挂起、立即继续（值绝不进入容量 0 的缓冲）。
        if capacity == Some(0) && has_recv_waiter {
            let reader_id = {
                let chan = self
                    .resources
                    .get_mut(chan_id)
                    .map_err(VmError::new)?
                    .as_channel_mut()
                    .map_err(VmError::new)?;
                chan.take_recv_waiter()
            };
            if let Some(reader_id) = reader_id {
                // 读取方恢复时压入 (值, 真)，与其多返回值绑定一致；select 等待者按信号分流。
                let delivered = Object::tuple(vec![value, Object::Bool(true)]);
                self.wake_channel_waiter(
                    reader_id,
                    chan_id,
                    crate::scheduler::SelectOp::Recv,
                    delivered,
                )?;
                // 发送原语无返回值：压 Nil 供语句位的 Pop 消费，保持值栈平衡。
                self.stack.push(Object::Nil);
                return Ok(());
            }
        }

        // 有缓冲且未满：直接入队，并可能满足一个等待读取方。
        let verdict = {
            let chan = self
                .resources
                .get(chan_id)
                .map_err(VmError::new)?
                .as_channel()
                .map_err(VmError::new)?;
            chan.try_send()
        };
        match verdict {
            crate::scheduler::TrySend::Enqueued => {
                let delivered_value = {
                    let chan = self
                        .resources
                        .get_mut(chan_id)
                        .map_err(VmError::new)?
                        .as_channel_mut()
                        .map_err(VmError::new)?;
                    chan.push(value);
                    // 入队可能满足一个等待读取方：弹出队首并连同读取方 id 一起取出。
                    match chan.take_recv_waiter() {
                        Some(reader_id) => {
                            let popped = chan.pop().unwrap_or(Object::Nil);
                            Some((reader_id, popped))
                        }
                        None => None,
                    }
                };
                if let Some((reader_id, popped)) = delivered_value {
                    // 读取方恢复时压入 (值, 真)；select 等待者按信号分流。
                    let delivered = Object::tuple(vec![popped, Object::Bool(true)]);
                    self.wake_channel_waiter(
                        reader_id,
                        chan_id,
                        crate::scheduler::SelectOp::Recv,
                        delivered,
                    )?;
                }
                // 发送原语无返回值：压 Nil 供语句位的 Pop 消费，保持值栈平衡。
                self.stack.push(Object::Nil);
                Ok(())
            }
            crate::scheduler::TrySend::Closed => Err(VmError::new("向已关闭的管道发送数据")
                .with_code(fan_object::CHANNEL_CLOSED)
                .recoverable()),
            crate::scheduler::TrySend::Full => {
                // 无缓冲无读取方，或有缓冲已满：值随发送等待登记存通道侧，挂起当前 fiber。
                {
                    let chan = self
                        .resources
                        .get_mut(chan_id)
                        .map_err(VmError::new)?
                        .as_channel_mut()
                        .map_err(VmError::new)?;
                    chan.add_send_waiter(fiber_id, value);
                }
                // 发送原语无返回值：恢复续体默认交付 Nil（由 call_native_resumable 建立），
                // 唤醒后维持栈平衡（语句位的 Pop 会消费它）。
                self.park_current(WaitCause::Send(chan_id))
            }
        }
    }

    /// `goChanRecv(chan)`：读取一个值，空则挂起；关闭耗尽返回 `(零值, 假)`。
    fn go_chan_recv(&mut self, argc: usize) -> VmResult<()> {
        let args = self.pop_args(argc)?;
        if args.len() != 1 {
            return Err(VmError::new(format!("读取 需要 1 个参数，实际 {argc} 个")));
        }
        let chan_id = Self::channel_id_of(&args[0])?;
        let fiber_id = self.require_fiber_id()?;

        // 1) 缓冲已有值（有界管道）：优先直接出队，并可能唤醒一个挂起的发送方。
        let buffered = {
            let chan = self
                .resources
                .get(chan_id)
                .map_err(VmError::new)?
                .as_channel()
                .map_err(VmError::new)?;
            chan.try_recv()
        };
        if let crate::scheduler::TryRecv::Value = buffered {
            let value = {
                let chan = self
                    .resources
                    .get_mut(chan_id)
                    .map_err(VmError::new)?
                    .as_channel_mut()
                    .map_err(VmError::new)?;
                chan.pop().unwrap_or(Object::Nil)
            };
            // 出队腾出一个槽位：若有发送方在等，唤醒最早者并交付其暂存值入缓冲。
            self.pump_one_send_waiter(chan_id)?;
            self.push_call_result(vec![value, Object::Bool(true)]);
            return Ok(());
        }
        if let crate::scheduler::TryRecv::Closed = buffered {
            // 关闭且缓冲耗尽：不挂起，返回 (零值, 假)。
            self.push_call_result(vec![Object::Nil, Object::Bool(false)]);
            return Ok(());
        }

        // 2) 缓冲为空：与挂起的发送方直接会合（无缓冲管道的握手路径）。
        //    待发送值随发送等待登记存在通道侧，不依赖发送 fiber 的私有态。
        let send_waiter = {
            let chan = self
                .resources
                .get_mut(chan_id)
                .map_err(VmError::new)?
                .as_channel_mut()
                .map_err(VmError::new)?;
            chan.take_send_waiter()
        };
        if let Some((sender_id, parked_value)) = send_waiter {
            // 发送方原语无返回值，唤醒时交付 Nil；select 等待者按信号分流。
            self.wake_channel_waiter(
                sender_id,
                chan_id,
                crate::scheduler::SelectOp::Send,
                Object::Nil,
            )?;
            self.push_call_result(vec![parked_value, Object::Bool(true)]);
            return Ok(());
        }

        // 3) 无值也无等待发送方：关闭态优先返回关闭，否则登记读取等待并挂起当前 fiber。
        let closed = {
            let chan = self
                .resources
                .get(chan_id)
                .map_err(VmError::new)?
                .as_channel()
                .map_err(VmError::new)?;
            chan.is_closed()
        };
        if closed {
            self.push_call_result(vec![Object::Nil, Object::Bool(false)]);
            return Ok(());
        }
        {
            let chan = self
                .resources
                .get_mut(chan_id)
                .map_err(VmError::new)?
                .as_channel_mut()
                .map_err(VmError::new)?;
            chan.add_recv_waiter(fiber_id);
        }
        // 交付值由唤醒方（发送/关闭）写入恢复续体；这里只登记等待条件并挂起。
        self.park_current(WaitCause::Recv(chan_id))
    }

    /// 缓冲腾出槽位后，若有发送方在等待：把最早发送方的暂存值入缓冲并唤醒它。
    /// 仅用于有界管道（无缓冲管道走 recv 的直接会合路径，不经此）。
    fn pump_one_send_waiter(&mut self, chan_id: u64) -> VmResult<()> {
        let waiter = {
            let chan = match self
                .resources
                .get_mut(chan_id)
                .map_err(VmError::new)?
                .as_channel_mut()
            {
                Ok(c) => c,
                Err(e) => return Err(VmError::new(e)),
            };
            match chan.take_send_waiter() {
                Some((sender_id, parked)) => {
                    chan.push(parked);
                    Some(sender_id)
                }
                None => None,
            }
        };
        if let Some(sender_id) = waiter {
            // 发送方唤醒交付 Nil；select 等待者按信号分流。
            self.wake_channel_waiter(
                sender_id,
                chan_id,
                crate::scheduler::SelectOp::Send,
                Object::Nil,
            )?;
        }
        Ok(())
    }

    /// `goChanClose(chan)`：关闭管道，重复关闭报错。
    fn go_chan_close(&mut self, argc: usize) -> VmResult<()> {
        let args = self.pop_args(argc)?;
        let chan_id = Self::channel_id_of(
            args.first()
                .ok_or_else(|| VmError::new("关闭管道 缺少管道参数"))?,
        )?;
        let chan = self
            .resources
            .get_mut(chan_id)
            .map_err(VmError::new)?
            .as_channel_mut()
            .map_err(VmError::new)?;
        chan.close().map_err(|e| {
            VmError::new(e)
                .with_code(fan_object::CHANNEL_DOUBLE_CLOSE)
                .recoverable()
        })?;
        // 关闭广播：先收集全部等待读取的 fiber id 再释放通道借用，随后统一唤醒
        //（普通读取者读到关闭态；select 读取者按信号分流并撤销其在其它通道的登记）。
        let readers: Vec<u64> = std::iter::from_fn(|| chan.take_recv_waiter()).collect();
        for reader_id in readers {
            self.wake_channel_waiter(
                reader_id,
                chan_id,
                crate::scheduler::SelectOp::Recv,
                Object::Nil,
            )?;
        }
        self.stack.push(Object::Nil);
        Ok(())
    }

    /// `goChanLen(chan)`：缓冲待读值数量。
    fn go_chan_len(&mut self, argc: usize) -> VmResult<()> {
        let args = self.pop_args(argc)?;
        let chan_id = Self::channel_id_of(
            args.first()
                .ok_or_else(|| VmError::new("长度 缺少管道参数"))?,
        )?;
        let len = self
            .resources
            .get(chan_id)
            .map_err(VmError::new)?
            .as_channel()
            .map_err(VmError::new)?
            .len();
        self.stack.push(Object::Int(len as i64));
        Ok(())
    }

    /// `goChanCap(chan)`：管道容量（无界为 -1，阶段 A 总有界）。
    fn go_chan_cap(&mut self, argc: usize) -> VmResult<()> {
        let args = self.pop_args(argc)?;
        let chan_id = Self::channel_id_of(
            args.first()
                .ok_or_else(|| VmError::new("容量 缺少管道参数"))?,
        )?;
        let cap = self
            .resources
            .get(chan_id)
            .map_err(VmError::new)?
            .as_channel()
            .map_err(VmError::new)?
            .capacity()
            .unwrap_or(usize::MAX);
        self.stack
            .push(Object::Int(if cap == usize::MAX { -1 } else { cap as i64 }));
        Ok(())
    }

    /// `goTaskWait(task)`：取任务结果；任务未完成则挂起当前 fiber。
    fn go_task_wait(&mut self, argc: usize) -> VmResult<()> {
        let args = self.pop_args(argc)?;
        let task_id = match args.first() {
            Some(Object::Handle(h)) if h.kind() == HandleKind::Task => h.id(),
            other => {
                return Err(VmError::new(format!(
                    "等待 期望任务句柄，实际为 {}",
                    other
                        .map(|o| o.kind().to_string())
                        .unwrap_or_else(|| "空".to_string())
                )))
            }
        };
        let state = match self.resources.get(task_id) {
            Ok(crate::scheduler::Resource::Fiber(f)) => f.state,
            Ok(crate::scheduler::Resource::Chan(_)) => {
                return Err(VmError::new("等待 的句柄是管道而非任务"))
            }
            Err(e) => return Err(VmError::new(e)),
        };
        match state {
            FiberState::Done => {
                let result = match self.resources.get(task_id) {
                    Ok(crate::scheduler::Resource::Fiber(f)) => {
                        f.result.clone().unwrap_or(Object::Nil)
                    }
                    _ => Object::Nil,
                };
                self.stack.push(result);
                Ok(())
            }
            FiberState::Failed => {
                let err = match self.resources.get(task_id) {
                    Ok(crate::scheduler::Resource::Fiber(f)) => {
                        f.error.clone().unwrap_or(Object::Nil)
                    }
                    _ => Object::Nil,
                };
                // 未恢复错误在等待处传播为规范错误。
                Err(VmError::new(format!(
                    "协程以未恢复的错误结束：{}",
                    err.inspect()
                )))
            }
            _ => {
                // 运行/就绪/等待中：挂起当前 fiber 直到该任务结束。
                // 任务结束时由 finish_current_fiber_with 把结果写入本 fiber 的恢复续体。
                self.park_current(WaitCause::Task(task_id))
            }
        }
    }

    /// `goTaskWaitAll(tasks)`：等待任务数组全部终结，按句柄顺序汇聚结果；任一任务
    /// 未恢复的错误在此传播。任务组期间不遗留未结算 fiber。
    ///
    /// **重入扫描模型**：单次调用只扫描一遍，发现未终结任务即挂起并立即返回（一次原生
    /// 调用至多挂起一次）。挂起点的恢复续体把 ip 指回 CallNative 指令起点且不携带任何值栈
    /// 交付（见 [`Vm::call_native_resumable`] 的 `reenter`），故每次被任务结束信号唤醒后，
    /// 整条原生带着仍在值栈上的实参从头重跑、重新扫描，直到全部任务终结才压入唯一一个
    /// 汇聚结果。这避免了在同一次原生调用内循环挂起造成的上下文切换时序错乱，也不会在
    /// 多次挂起/唤醒间泄漏交付值。
    ///
    /// `wait_all_state` 缓存已解析的任务 id 列表并随 fiber 整体 swap（snapshot 用 `take`
    /// 搬出、load 装回），使重入无需反复解包句柄数组；一次全新调用因上轮结束时已置 None
    /// 而不会串用旧列表。
    fn go_task_wait_all(&mut self, argc: usize) -> VmResult<()> {
        // 重入模型：挂起时恢复点指回 CallNative 指令起点、续体不做值栈交付；每次被任务
        // 结束信号唤醒后，整条原生从实参开始重新执行（实参仍在值栈上），重新扫描全部任务。
        //
        // wait_all_state 仅用于把「已解析的任务 id 列表」随 fiber 搬运，避免重入时反复解包
        // 句柄数组；字段为 Some ⇔ 本次是唤醒后的重入（首跑为 None，见 snapshot/load 的 take
        // 语义），全新调用因上一次结束时已置 None 而不会串用旧列表。
        //
        // 栈平衡：重入续体不压任何交付值，本函数无论经历多少次挂起/唤醒，最终只在汇聚完成
        // 后压入唯一一个结果数组，与 CallNative 语句位/初值位的单次消费严格对齐。
        if self.wait_all_state.is_none() {
            let args = self.pop_args(argc)?;
            let handle_array = match args.first() {
                Some(Object::Array(a)) => a.0.borrow().clone(),
                other => {
                    return Err(VmError::new(format!(
                        "等待全部 期望任务句柄数组，实际为 {}",
                        other
                            .map(|o| o.kind().to_string())
                            .unwrap_or_else(|| "空".to_string())
                    )))
                }
            };
            let mut task_ids = Vec::with_capacity(handle_array.len());
            for item in &handle_array {
                match item {
                    Object::Handle(h) if h.kind() == HandleKind::Task => task_ids.push(h.id()),
                    other => {
                        return Err(VmError::new(format!(
                            "等待全部 的数组元素必须是任务句柄，实际为 {}",
                            other.kind()
                        )))
                    }
                }
            }
            self.wait_all_state = Some(crate::scheduler::WaitAllState { task_ids });
        }

        let task_ids = self
            .wait_all_state
            .as_ref()
            .expect("等待全部 状态存在")
            .task_ids
            .clone();

        // 单次扫描：找到第一个未终结任务就挂起（一次调用至多挂起一次，唤醒后重入再扫）。
        for &id in &task_ids {
            let state = match self.resources.get(id) {
                Ok(crate::scheduler::Resource::Fiber(f)) => f.state,
                Ok(crate::scheduler::Resource::Chan(_)) => {
                    return Err(VmError::new("等待全部 的句柄是管道而非任务"))
                }
                Err(e) => return Err(VmError::new(e)),
            };
            if !matches!(state, FiberState::Done | FiberState::Failed) {
                // 挂起当前 fiber（TaskGroup 信号唤醒，不做值栈交付），由
                // finish_current_fiber_with 在该任务结束时唤醒后重入再扫。
                return self.park_current(WaitCause::TaskGroup(id));
            }
        }

        // 全部终结：按句柄顺序汇聚结果，遇首个失败任务即传播其错误（结构化保证）。
        let mut results = Vec::with_capacity(task_ids.len());
        for id in task_ids {
            match self.resources.get(id) {
                Ok(crate::scheduler::Resource::Fiber(f)) => match f.state {
                    FiberState::Done => results.push(f.result.clone().unwrap_or(Object::Nil)),
                    _ => {
                        let err = f.error.clone().unwrap_or(Object::Nil);
                        self.wait_all_state = None;
                        return Err(VmError::new(format!(
                            "协程以未恢复的错误结束：{}",
                            err.inspect()
                        )));
                    }
                },
                _ => return Err(VmError::new("等待全部 读取任务结果时资源类型错误")),
            }
        }
        self.wait_all_state = None;
        self.stack.push(Object::array(results));
        Ok(())
    }

    /// 从描述符字典取字符串键对应的值（缺失返回 Nil）。
    fn dict_field(dict: &fan_object::FanDict, key: &str) -> Object {
        dict.get(&Object::Str(key.into())).unwrap_or(Object::Nil)
    }

    /// 首次进入 goSelect 时把凡语描述符解析为随 fiber 搬运的 SelectState。
    ///
    /// 入参约定（命名分层：与宿主通信的字段键用英文）：
    /// - 分支数组：`[{"op":"recv","chan":句柄}, {"op":"send","chan":句柄,"value":值}, ...]`
    /// - 第二参数 has_else：布尔，提供 `否则` 为真。
    fn parse_select_args(&mut self, argc: usize) -> VmResult<crate::scheduler::SelectState> {
        let args = self.pop_args(argc)?;
        let branch_array = match args.first() {
            Some(Object::Array(a)) => a.0.borrow().clone(),
            other => {
                return Err(VmError::new(format!(
                    "选择 期望分支描述符数组作为首参，实际为 {}",
                    other
                        .map(|o| o.kind().to_string())
                        .unwrap_or_else(|| "空".to_string())
                )))
            }
        };
        let has_else = matches!(args.get(1), Some(Object::Bool(true)));
        let mut branches = Vec::with_capacity(branch_array.len());
        for (index, item) in branch_array.iter().enumerate() {
            let Object::Dict(dict) = item else {
                return Err(VmError::new(format!(
                    "选择 的第 {index} 个分支必须是字典描述符，实际为 {}",
                    item.kind()
                )));
            };
            let op_str = match Self::dict_field(dict, "op") {
                Object::Str(s) => s.to_string(),
                other => {
                    return Err(VmError::new(format!(
                        "选择 分支 {index} 的 op 必须是字符串 recv/send，实际为 {}",
                        other.kind()
                    )))
                }
            };
            let chan_id = Self::channel_id_of(&Self::dict_field(dict, "chan"))?;
            let (op, value) = match op_str.as_str() {
                "recv" => (crate::scheduler::SelectOp::Recv, None),
                "send" => (
                    crate::scheduler::SelectOp::Send,
                    Some(Self::dict_field(dict, "value")),
                ),
                other => {
                    return Err(VmError::new(format!(
                        "选择 分支 {index} 的 op 非法：{other}（仅支持 recv/send）"
                    )))
                }
            };
            branches.push(crate::scheduler::SelectBranch {
                index,
                op,
                chan_id,
                value,
            });
        }
        Ok(crate::scheduler::SelectState {
            branches,
            has_else,
            woken_branch: None,
            woken_outcome: None,
        })
    }

    /// `goSelect(branches, has_else)`：多路复用管道收发。
    ///
    /// 采用与 等待全部 相同的**重入扫描模型**：首次解析描述符并缓存到 select_state；
    /// 每次进入按声明序扫描，第一个可立即操作的分支即执行其收发并返回结果；多就绪时
    /// 声明序保证确定性。全不可操作时：有 `否则` 立即返回 else 标记（不挂起）；否则把
    /// 当前 fiber 登记到所有分支通道的 waiter 队列后挂起，任一通道可操作即信号唤醒、
    /// 重入重扫，并先撤销该 fiber 在其余通道的登记，避免重复触发/幽灵唤醒。
    ///
    /// 返回值（凡侧 SDK 据此分派回调）：
    /// - 命中读取分支：`(分支序号, 收到值, 真)`；关闭耗尽：`(分支序号, 空, 假)`。
    /// - 命中发送分支：`(分支序号, 空, 真)`。
    /// - 走了否则：`(-1, 空, 假)`。
    fn go_select(&mut self, argc: usize) -> VmResult<()> {
        if self.select_state.is_none() {
            self.select_state = Some(self.parse_select_args(argc)?);
        }
        let fiber_id = self.require_fiber_id()?;

        // 0) 重入路径：挂起期间已被某通道唤醒，唤醒路径已把命中分支序号与交付结果
        //    写入 select_state。直接提交记录结果，不再重扫——握手在唤醒方已完成，
        //    通道此刻可能已恢复空态，重扫会误判为不可操作而再次挂起（死锁）。
        if let Some(branch_index) = self
            .select_state
            .as_ref()
            .expect("选择 状态存在")
            .woken_branch
        {
            let (value, ok) = self
                .select_state
                .as_ref()
                .expect("选择 状态存在")
                .woken_outcome
                .clone()
                .unwrap_or((Object::Nil, false));
            self.select_state = None;
            self.push_call_result(vec![
                Object::Int(branch_index as i64),
                value,
                Object::Bool(ok),
            ]);
            return Ok(());
        }

        // 取出本轮分支快照（select_state 仍保留，直到本原生最终返回才清空）。
        let branches = self
            .select_state
            .as_ref()
            .expect("选择 状态存在")
            .branches
            .clone();
        let has_else = self.select_state.as_ref().expect("选择 状态存在").has_else;

        // 1) 按声明序扫描可立即操作的分支，命中即执行并返回；多就绪时声明序保证确定性。
        for branch in &branches {
            let ready = self.select_branch_ready(branch)?;
            if !ready {
                continue;
            }
            let result = self.commit_select_branch(branch, fiber_id)?;
            self.select_state = None;
            self.push_call_result(result);
            return Ok(());
        }

        // 2) 全不可操作：有否则则非阻塞返回 else 标记（不挂起）。
        if has_else {
            self.select_state = None;
            self.push_call_result(vec![Object::Int(-1), Object::Nil, Object::Bool(false)]);
            return Ok(());
        }

        // 3) 无否则：登记到所有分支通道的 waiter 队列，多路等待后挂起。
        //    同一 fiber 在多个通道各登记一次；唤醒路径会撤销其余通道的幽灵登记。
        for branch in &branches {
            let chan = self
                .resources
                .get_mut(branch.chan_id)
                .map_err(VmError::new)?
                .as_channel_mut()
                .map_err(VmError::new)?;
            match branch.op {
                crate::scheduler::SelectOp::Recv => chan.add_recv_waiter(fiber_id),
                crate::scheduler::SelectOp::Send => {
                    // 发送分支的值随等待登记存通道侧（fiber 挂起后私有态会被换出）。
                    let value = branch.value.clone().unwrap_or(Object::Nil);
                    chan.add_send_waiter(fiber_id, value);
                }
            }
        }
        // 调度器等待集只记一条（死锁判定用），多路细节在各通道 waiter 表里。
        self.scheduler.add_waiting(fiber_id, WaitCause::Select);
        Err(VmError::new(YIELD_SENTINEL))
    }

    /// 判定某选择分支此刻是否可立即操作（只判定不改状态）。
    fn select_branch_ready(&self, branch: &crate::scheduler::SelectBranch) -> VmResult<bool> {
        let chan = self
            .resources
            .get(branch.chan_id)
            .map_err(VmError::new)?
            .as_channel()
            .map_err(VmError::new)?;
        Ok(match branch.op {
            // 读取：缓冲有值、已关闭（耗尽也立即返回关闭态）、或有发送方等待会合。
            crate::scheduler::SelectOp::Recv => {
                !chan.is_empty() || chan.is_closed() || chan.send_waiter_count() > 0
            }
            // 发送：关闭属编程错误（在 commit 阶段报）；可入队或有读取方会合即就绪。
            crate::scheduler::SelectOp::Send => {
                matches!(chan.try_send(), crate::scheduler::TrySend::Enqueued)
            }
        })
    }

    /// 执行一个已判定就绪的选择分支，返回压栈用的三元组结果。
    fn commit_select_branch(
        &mut self,
        branch: &crate::scheduler::SelectBranch,
        fiber_id: u64,
    ) -> VmResult<Vec<Object>> {
        let idx = Object::Int(branch.index as i64);
        match branch.op {
            crate::scheduler::SelectOp::Recv => {
                // 复用既有读取的三段优先级：缓冲 → 发送方会合 → 关闭态。
                let verdict = {
                    let chan = self
                        .resources
                        .get(branch.chan_id)
                        .map_err(VmError::new)?
                        .as_channel()
                        .map_err(VmError::new)?;
                    chan.try_recv()
                };
                if let crate::scheduler::TryRecv::Value = verdict {
                    let value = {
                        let chan = self
                            .resources
                            .get_mut(branch.chan_id)
                            .map_err(VmError::new)?
                            .as_channel_mut()
                            .map_err(VmError::new)?;
                        chan.pop().unwrap_or(Object::Nil)
                    };
                    self.pump_one_send_waiter(branch.chan_id)?;
                    return Ok(vec![idx, value, Object::Bool(true)]);
                }
                if let crate::scheduler::TryRecv::Closed = verdict {
                    return Ok(vec![idx, Object::Nil, Object::Bool(false)]);
                }
                // Pending：与等待中的发送方会合。
                let send_waiter = {
                    let chan = self
                        .resources
                        .get_mut(branch.chan_id)
                        .map_err(VmError::new)?
                        .as_channel_mut()
                        .map_err(VmError::new)?;
                    chan.take_send_waiter()
                };
                if let Some((sender_id, parked)) = send_waiter {
                    self.wake_channel_waiter(
                        sender_id,
                        branch.chan_id,
                        crate::scheduler::SelectOp::Send,
                        Object::Nil,
                    )?;
                    return Ok(vec![idx, parked, Object::Bool(true)]);
                }
                // 关闭竞态兜底：判定后被关闭。
                Ok(vec![idx, Object::Nil, Object::Bool(false)])
            }
            crate::scheduler::SelectOp::Send => {
                let value = branch.value.clone().unwrap_or(Object::Nil);
                let (capacity, has_recv_waiter) = {
                    let chan = self
                        .resources
                        .get(branch.chan_id)
                        .map_err(VmError::new)?
                        .as_channel()
                        .map_err(VmError::new)?;
                    (chan.capacity(), chan.recv_waiter_count() > 0)
                };
                if capacity == Some(0) && has_recv_waiter {
                    // 无缓冲会合：把值交给读取方并唤醒。
                    let reader_id = {
                        let chan = self
                            .resources
                            .get_mut(branch.chan_id)
                            .map_err(VmError::new)?
                            .as_channel_mut()
                            .map_err(VmError::new)?;
                        chan.take_recv_waiter()
                    };
                    if let Some(reader_id) = reader_id {
                        let delivered = Object::tuple(vec![value, Object::Bool(true)]);
                        self.wake_channel_waiter(
                            reader_id,
                            branch.chan_id,
                            crate::scheduler::SelectOp::Recv,
                            delivered,
                        )?;
                    }
                } else {
                    // 有缓冲且未满：入队并可能满足一个等待读取方。
                    let delivered_value = {
                        let chan = self
                            .resources
                            .get_mut(branch.chan_id)
                            .map_err(VmError::new)?
                            .as_channel_mut()
                            .map_err(VmError::new)?;
                        if chan.is_closed() {
                            return Err(VmError::new("向已关闭的管道发送数据"));
                        }
                        chan.push(value);
                        match chan.take_recv_waiter() {
                            Some(reader_id) => {
                                let popped = chan.pop().unwrap_or(Object::Nil);
                                Some((reader_id, popped))
                            }
                            None => None,
                        }
                    };
                    if let Some((reader_id, popped)) = delivered_value {
                        let delivered = Object::tuple(vec![popped, Object::Bool(true)]);
                        self.wake_channel_waiter(
                            reader_id,
                            branch.chan_id,
                            crate::scheduler::SelectOp::Recv,
                            delivered,
                        )?;
                    }
                }
                let _ = fiber_id;
                Ok(vec![idx, Object::Nil, Object::Bool(true)])
            }
        }
    }

    /// 退出当前（最内层）字节码函数帧并做完整清理。
    ///
    /// `normal_result` 为 `Return`/`ReturnLocal` 已求出的正常返回值；`is_throw` 标明
    /// 本次退出是否由 `崩溃了` 哨兵触发的栈展开。清理顺序与原递归实现严格一致：
    /// 先 LIFO 跑 `稍后`（其中 `恢复()` 可接管抛出）、再取 return_slot 最新值、
    /// 弹帧并关闭本帧 open upvalue、回收局部槽与操作数栈、最后压入返回值。
    /// 返回 `Ok(true)` 表示抛出已被本帧 `恢复()` 接管（应停止上抛、按正常返回继续）。
    fn exit_call_frame(&mut self, mut normal_result: Object, is_throw: bool) -> VmResult<bool> {
        // 后进先出执行本帧登记的 稍后 闭包；仅在有抛出时才可能出现 恢复()。
        // 必须在弹出本帧之前执行：defer 闭包经 upvalue 写本帧局部槽时，写穿透
        // 逻辑要在帧栈中找到本帧的 open upvalue，提前 pop 会让更新丢失。
        let mut caught = false;
        if self
            .frames
            .last()
            .map(|f| !f.defers.is_empty())
            .unwrap_or(false)
        {
            let before = self.pending_throw.clone();
            let deferred: Vec<Object> = self
                .frames
                .last_mut()
                .expect("函数帧存在")
                .defers
                .drain(..)
                .rev()
                .map(|d| d.closure)
                .collect();
            for closure in deferred {
                self.call_value_zero(closure)?;
            }
            // 恢复() 会把 pending_throw 取走：取走即本帧已接管，停止继续上抛。
            if is_throw && before.is_some() && self.pending_throw.is_none() {
                caught = true;
            }
        }

        // 返回 标识符 记录的来源槽：defer 执行后该槽已含最新值，truncate 前先取出，
        // 用它覆盖 ReturnLocal 在 defer 之前读出的旧返回值。
        let return_slot_value = self
            .frames
            .last()
            .and_then(|f| f.return_slot)
            .and_then(|abs| self.slots.get(abs).cloned());

        let base = self.frames.last().expect("函数帧存在").slot_base;
        let stack_base = self.frames.last().expect("函数帧存在").stack_base;
        let mut finished = self.frames.pop().expect("函数帧存在");
        self.runtime.borrow_mut().pop_fn();
        // 关闭本帧创建的 open upvalue（abs_pos 非哨兵）：把对应局部槽当前值搬进
        // cell，使闭包在槽位回收后仍持有该变量；来自外层的入参 upvalue 原样保留。
        for (abs_pos, upvalue) in finished.open_upvalues.drain(..) {
            if abs_pos != usize::MAX {
                if let Some(value) = self.slots.get(abs_pos).cloned() {
                    *upvalue.borrow_mut() = value;
                }
            }
        }
        // 回收本帧槽位。
        self.slots.truncate(base);
        // 回收本帧操作数栈：截断到进入本帧时记录的基址，丢弃函数体执行期间压入的
        // 所有临时操作数，再把返回值压在调用方栈顶，保证嵌套调用互不污染。
        self.stack.truncate(stack_base);

        if is_throw && !caught {
            // 抛出未被接管：不压返回值，交由上层帧继续栈展开。
            return Ok(false);
        }
        if let Some(updated) = return_slot_value {
            normal_result = updated;
        }
        self.stack.push(normal_result);
        Ok(caught)
    }

    /// 处理函数帧的正常 `返回`：清理当前帧并把返回值压回调用方栈。
    ///
    /// 帧循环化后 `返回` 不再沿 Rust 栈 `return`，而是就地退出最内层函数帧，
    /// 由 `execute` 主循环的下一次迭代继续执行调用方。入口帧只由 `Halt` 终止，
    /// 不会走到这里；若仅剩入口帧却遇到 `返回`，按 VM 内部错误上报。
    fn handle_frame_return(&mut self, result: Object, is_throw: bool) -> VmResult<()> {
        // 事件循环模式下，派生 fiber 的入口是单个函数帧：它返回到帧深度 0 即代表整个
        // fiber 正常结束，透出结束哨兵交事件循环收口（不能真的 pop 到无帧，否则取指 panic）。
        // 主模块入口帧以 Halt 终结；测试运行器等嵌套驱动不在事件循环模式，走普通收口。
        if !is_throw && self.in_fiber_event_loop && self.frames.len() == 1 && self.drive_floor == 0
        {
            self.run_bottom_frame_defers()?;
            self.fiber_result = Some(result);
            return Err(VmError::new(FIBER_DONE_SENTINEL));
        }
        // 本次驱动的最底帧判定：帧深度（去掉当前帧后）等于驱动下限，说明这是
        // run_to_depth/独立调用的收口帧，退出即合法返回；顶层 execute（floor=0）中
        // 入口帧只由 Halt 终止，函数帧下面必有调用方帧，不会命中此条件。
        let is_drive_bottom = self.frames.len().saturating_sub(1) <= self.drive_floor;
        if self.frames.is_empty() {
            return Err(VmError::new("函数返回到达入口帧，缺少调用帧"));
        }
        let caught = self.exit_call_frame(result, is_throw)?;
        if is_throw && !caught {
            if is_drive_bottom {
                // 已展开到本次驱动边界：把哨兵透出给外层 run_module/invoke_zero_arg 收口。
                return Err(VmError::new(THROW_SENTINEL));
            }
            // 抛出未被本帧接管：继续向上展开调用方帧，直到被某帧 恢复() 接管或到驱动边界。
            self.unwind_throw()?;
        }
        Ok(())
    }

    /// 执行 fiber 入口帧登记的全部 `稍后`（LIFO），用于 fiber 正常结束前的清理。
    /// 入口帧无调用方，defer 闭包以 run_to_depth 同步驱动。
    fn run_bottom_frame_defers(&mut self) -> VmResult<()> {
        let deferred: Vec<Object> = match self.frames.last_mut() {
            Some(frame) => frame.defers.drain(..).rev().map(|d| d.closure).collect(),
            None => return Ok(()),
        };
        for closure in deferred {
            self.call_value_zero(closure)?;
        }
        Ok(())
    }

    /// `崩溃了` 触发的栈展开：从当前帧起逐帧退出，执行每帧 `稍后` 并给 `恢复()` 接管机会。
    ///
    /// 某帧的 `稍后` 中调用 `恢复()` 取走 pending_throw 后即停止展开（该帧已压入空返回值，
    /// 控制流回到正常取指）；否则一路展开到入口帧，由 `run_module`/`invoke_zero_arg`
    /// 把哨兵转成对外的「未恢复的崩溃」错误。
    fn unwind_throw(&mut self) -> VmResult<()> {
        // 事件循环模式下，fiber 的最底帧是其入口帧：展开到它为止（保留入口帧），
        // 由事件循环按 THROW 哨兵终结该 fiber，避免把帧链清空导致后续取指 panic。
        // run_to_depth 嵌套驱动有 drive_floor 边界，测试运行器等非事件循环路径不受影响。
        let floor = if self.in_fiber_event_loop && self.drive_floor == 0 {
            1
        } else {
            self.drive_floor
        };
        while self.frames.len() > floor {
            let caught = self.exit_call_frame(Object::Nil, true)?;
            if caught {
                return Ok(());
            }
        }
        // 已展开到驱动边界：重新抛出哨兵，由最外层 run_module/invoke_zero_arg 转规范错误。
        Err(VmError::new(THROW_SENTINEL))
    }

    /// 驱动取指执行，直到帧深度回落至 `target_depth`（用于标签处理器、`稍后` 等
    /// 需要在指令处理过程中同步跑完一个完整子调用的场景）。
    ///
    /// 子调用通过 `enter_call_frame` 建帧后调用本方法：内层 `execute_steps` 持续取指，
    /// 子函数帧 `返回` 时帧深度回到 `target_depth` 即返回，其返回值已压在值栈上。
    fn run_to_depth(&mut self, target_depth: usize) -> VmResult<()> {
        // 记录外层驱动下限，使目标帧在 `返回` 弹到该深度时正常收口而非误报缺帧。
        let prev_floor = self.drive_floor;
        self.drive_floor = target_depth;
        let outcome = self.run_to_depth_inner(target_depth);
        self.drive_floor = prev_floor;
        outcome
    }

    fn run_to_depth_inner(&mut self, target_depth: usize) -> VmResult<()> {
        loop {
            if self.frames.len() <= target_depth {
                return Ok(());
            }
            self.execute_steps()?;
        }
    }

    /// 以零个实参调用一个字节码闭包（供 `稍后` 队列执行），丢弃其返回值。
    fn call_value_zero(&mut self, callee: Object) -> VmResult<()> {
        let closure = self.functions.borrow().lookup(&callee);
        if let Some(closure) = closure {
            let module_id = closure.module_id;
            let index = closure.function_index;
            let upvalues = closure.upvalues.clone();
            drop(closure);
            // 稍后 项需在当前帧退出清理中同步跑完：建帧后驱动到帧深度回落。
            let target = self.frames.len();
            self.enter_call_frame(module_id, index, upvalues, Vec::new())?;
            return self.run_to_depth(target);
        }
        match callee {
            Object::Builtin(builtin) => self.invoke_builtin(&builtin, Vec::new()),
            other => Err(VmError::new(format!("稍后 项不可调用：{}", other.kind()))),
        }
    }

    /// 零参调用一个可调用对象（测试运行器逐用例调用测试函数用），返回其返回值。
    ///
    /// 与字节码 `Call 0` 同路径：字节码闭包经闭包身份表解析后以新帧执行，内建函数
    /// 直接调用。调用结束后从值栈取回返回值，便于调用方断言或仅确认未抛错。
    ///
    /// 并发支持：测试运行器在模块整体 `run`（已终结主 fiber、clear_current）之后逐用例
    /// 调用，此时调度器无 current。若仍走 `run_to_depth` 快速路径，测试函数内的管道收发/
    /// 启动/等待会因「缺少当前 fiber」失败，派生协程也无人调度。故无 current 时改以主
    /// fiber 身份建帧并经事件循环驱动，使并发原语与协作式切换正常工作；用例结束后复位
    /// 调度次序与资源表，保证逐用例隔离、不泄漏句柄。
    pub fn invoke_zero_arg(&mut self, callee: Object) -> VmResult<Object> {
        // 测试运行器逐用例经本入口调用，而非 run_module；这里同样要进入 VM 重入桥
        // 窗口（with_vm 可嵌套、后进先出），否则用例内 FFI 回调找不到引擎 hook。
        crate::bridge::with_vm(self as *mut Self, || {
            if self.scheduler.current().is_some() {
                return self.invoke_zero_arg_direct(callee);
            }
            self.invoke_zero_arg_as_main_fiber(callee)
        })
    }

    /// 非并发快速路径：建帧后驱动到帧深度回落，不进入协程事件循环（既有零回归行为）。
    fn invoke_zero_arg_direct(&mut self, callee: Object) -> VmResult<Object> {
        let result = self.call_value_zero(callee);
        let value = self.stack.pop().unwrap_or(Object::Nil);
        match result {
            Err(e) if e.message == THROW_SENTINEL => {
                // 与 run_module 一致：无人 恢复 的崩溃转成对外的规范错误（保留错误码）。
                let thrown = self.pending_throw.clone().unwrap_or(Object::Nil);
                self.pending_throw = None;
                Err(Self::uncaught_throw_error(&thrown))
            }
            Err(e) => Err(e),
            Ok(()) => Ok(value),
        }
    }

    /// 以主 fiber 身份驱动一个零参测试闭包：建入口帧 → 事件循环 → 复位调度/资源状态。
    fn invoke_zero_arg_as_main_fiber(&mut self, callee: Object) -> VmResult<Object> {
        // 仅字节码闭包可作为 fiber 入口（内建无独立挂起点，走直接调用即可）。
        // 先在不可变借用内取出建帧所需字段并结束借用，避免跨 &mut self 调用持有引用。
        let (module_id, index, upvalues) = {
            let Some(closure) = self.functions.borrow().lookup(&callee) else {
                return self.invoke_zero_arg_direct(callee);
            };
            (
                closure.module_id,
                closure.function_index,
                closure.upvalues.clone(),
            )
        };

        let stack_base = self.stack.len();
        let slot_base = self.slots.len();
        self.enter_call_frame(module_id, index, upvalues, Vec::new())?;
        self.scheduler.set_current(MAIN_FIBER_ID);

        let outcome = self.run_fiber_event_loop();

        // 先取出主 fiber 未恢复的崩溃值（复位会清空 pending_throw），再统一复位本次用例的
        // 全部 fiber 私有态与调度/资源残留，保证逐用例隔离。事件循环把测试函数当主 fiber
        // 入口，FIBER_DONE 路径保留入口帧不弹（为派生 fiber 收口设计），故这里统一截断
        // 帧/槽/标记到调用前基址，避免下一用例帧链累积导致取指越界。
        let result = match outcome {
            // 主 fiber 未恢复的崩溃：run_fiber_event_loop 透出 THROW 哨兵，转规范错误。
            Err(e) if e.message == THROW_SENTINEL => {
                let thrown = self.pending_throw.clone().unwrap_or(Object::Nil);
                Err(Self::uncaught_throw_error(&thrown))
            }
            Err(e) => Err(e),
            Ok(value) => Ok(value),
        };

        self.frames.clear();
        self.marks.clear();
        self.slots.truncate(slot_base);
        self.stack.truncate(stack_base);
        self.scheduler.reset_scheduling();
        self.resources.clear();
        self.main_finished = false;
        self.fiber_result = None;
        self.pending_resume = None;
        self.pending_throw = None;
        self.wait_all_state = None;
        self.select_state = None;

        result
    }

    fn push_call_result(&mut self, values: Vec<Object>) {
        match values.len() {
            0 => self.stack.push(Object::Nil),
            1 => self.stack.push(values.into_iter().next().unwrap()),
            _ => self.stack.push(Object::tuple(values)),
        }
    }

    /// 读取当前帧槽位中的对象。
    fn slot(&self, frame_base: usize, slot: usize) -> Object {
        self.slots
            .get(frame_base + slot)
            .cloned()
            .unwrap_or(Object::Nil)
    }

    /// 写入当前帧槽位，槽位不足时扩展；若该槽已被闭包以 open upvalue 捕获，
    /// 同步刷新共享 cell，使帧内赋值对所有持有该 upvalue 的闭包立即可见。
    fn set_slot(&mut self, frame_base: usize, slot: usize, value: Object) {
        let target = frame_base + slot;
        if target >= self.slots.len() {
            self.slots.resize(target + 1, Object::Nil);
        }
        self.slots[target] = value.clone();
        if let Some(frame) = self.frames.last() {
            let linked: Vec<Upvalue> = frame
                .open_upvalues
                .iter()
                .filter(|(pos, _)| *pos == target)
                .map(|(_, up)| Rc::clone(up))
                .collect();
            for up in linked {
                *up.borrow_mut() = value.clone();
            }
        }
    }

    /// 取当前帧的第 `idx` 个 upvalue 句柄（含闭包入参与本帧新建的 open upvalue）。
    fn frame_upvalue(&self, idx: usize) -> VmResult<Upvalue> {
        let frame = self.frames.last().ok_or_else(|| VmError::new("无调用帧"))?;
        frame
            .open_upvalues
            .get(idx)
            .map(|(_, up)| Rc::clone(up))
            .ok_or_else(|| VmError::new(format!("upvalue 索引 {idx} 越界")))
    }

    /// 捕获当前帧的局部槽 `slot`：若已有 open 句柄则复用，否则新建并登记。
    ///
    /// 复用保证同一槽位被多个闭包捕获时共享同一个 cell，写入彼此可见。
    fn capture_local(&mut self, slot: u16) -> VmResult<Upvalue> {
        let frame = self
            .frames
            .last_mut()
            .ok_or_else(|| VmError::new("无调用帧"))?;
        let base = frame.slot_base;
        let abs_pos = base + slot as usize;
        if let Some((_, up)) = frame.open_upvalues.iter().find(|(pos, _)| *pos == abs_pos) {
            return Ok(Rc::clone(up));
        }
        let initial = self.slots.get(abs_pos).cloned().unwrap_or(Object::Nil);
        let up: Upvalue = Rc::new(RefCell::new(initial));
        frame.open_upvalues.push((abs_pos, Rc::clone(&up)));
        Ok(up)
    }

    /// 复用当前帧已有的第 `idx` 个 upvalue 句柄（跨多层嵌套时透传）。
    fn capture_upvalue(&self, idx: u16) -> VmResult<Upvalue> {
        self.frame_upvalue(idx as usize)
    }

    /// 为绑定方法解析 upvalue：方法体引用的模块顶层名最终落到所属模块入口帧的
    /// 局部槽。按编译期描述链，从该入口帧逐个取/建 open 句柄（from_local）或
    /// 透传同帧上一层 upvalue（from_local=false）。
    /// 解析方法目标的 upvalue：优先用 MakeClosure 时持久化的闭包（跨模块场景，
    /// 被导入模块入口帧已弹出），缺失时回退按当前栈上模块入口帧解析（同模块前置引用）。
    fn resolve_method_upvalues(&mut self, target: &MethodTarget) -> VmResult<Vec<Upvalue>> {
        match &target.closure {
            Some(closure) => Ok(closure.upvalues.clone()),
            None => self.build_method_upvalues(target.module_id, target.fn_index),
        }
    }

    fn build_method_upvalues(
        &mut self,
        module_id: ModuleId,
        fn_index: u16,
    ) -> VmResult<Vec<Upvalue>> {
        let module = self.module_chunk(module_id)?;
        let func = module
            .functions
            .get(fn_index as usize)
            .ok_or_else(|| VmError::new(format!("函数表索引 {fn_index} 越界")))?;
        // 方法 upvalue 的根是其所属模块的入口帧（栈中同模块最浅的帧）。
        let frame_pos = self
            .frames
            .iter()
            .position(|f| f.module_id == module_id)
            .ok_or_else(|| VmError::new("绑定方法时找不到所属模块入口帧"))?;
        let base = self.frames[frame_pos].slot_base;
        let mut captured: Vec<Upvalue> = Vec::with_capacity(func.upvalues.len());
        for desc in &func.upvalues {
            let up = if desc.from_local {
                let abs = base + desc.index as usize;
                if let Some((_, up)) = self.frames[frame_pos]
                    .open_upvalues
                    .iter()
                    .find(|(pos, _)| *pos == abs)
                {
                    Rc::clone(up)
                } else {
                    let initial = self.slots.get(abs).cloned().unwrap_or(Object::Nil);
                    let cell: Upvalue = Rc::new(RefCell::new(initial));
                    self.frames[frame_pos]
                        .open_upvalues
                        .push((abs, Rc::clone(&cell)));
                    cell
                }
            } else {
                Rc::clone(
                    captured
                        .get(desc.index as usize)
                        .ok_or_else(|| VmError::new("绑定方法 upvalue 链断裂"))?,
                )
            };
            captured.push(up);
        }
        Ok(captured)
    }

    /// 下标读取，语义对齐树遍历求值器：数组按整数下标、字符串产字符、
    /// 字典按键查找（缺失返回空）。
    fn get_index(&self, target: &Object, index: &Object) -> VmResult<Object> {
        match target.unwrap_named() {
            Object::Array(arr) => {
                let Some(i) = index.as_int() else {
                    return Err(VmError::new(format!(
                        "数组下标必须是整数，实际是 {}",
                        index.kind()
                    )));
                };
                let len = arr.len() as i64;
                if i < 0 || i >= len {
                    return Err(VmError::new(format!(
                        "数组下标越界：长度 {}，下标 {}",
                        len, i
                    )));
                }
                Ok(arr.get(i as usize).unwrap_or(Object::Nil))
            }
            Object::Str(text) => {
                let Some(i) = index.as_int() else {
                    return Err(VmError::new(format!(
                        "字符串下标必须是整数，实际是 {}",
                        index.kind()
                    )));
                };
                let chars: Vec<char> = text.chars().collect();
                if i < 0 || i as usize >= chars.len() {
                    return Err(VmError::new(format!(
                        "字符串下标越界：长度 {}，下标 {}",
                        chars.len(),
                        i
                    )));
                }
                Ok(Object::Char(chars[i as usize]))
            }
            Object::Dict(dict) => {
                if !index.is_dict_key() {
                    return Err(VmError::new(format!(
                        "不支持的字典键类型：{}",
                        index.kind()
                    )));
                }
                Ok(dict.get(index).unwrap_or(Object::Nil))
            }
            other => Err(VmError::new(format!("{} 不支持下标访问", other.kind()))),
        }
    }

    /// 下标写入：数组就地替换、字典按键写入。
    fn set_index(&self, target: &Object, index: &Object, value: Object) -> VmResult<()> {
        match target.unwrap_named() {
            Object::Array(arr) => {
                let Some(i) = index.as_int() else {
                    return Err(VmError::new(format!(
                        "数组下标必须是整数，实际是 {}",
                        index.kind()
                    )));
                };
                let len = arr.len() as i64;
                if i < 0 || i >= len {
                    return Err(VmError::new(format!(
                        "数组下标越界：长度 {}，下标 {}",
                        len, i
                    )));
                }
                arr.set(i as usize, value);
                Ok(())
            }
            Object::Dict(mut dict) => {
                if !index.is_dict_key() {
                    return Err(VmError::new(format!(
                        "不支持的字典键类型：{}",
                        index.kind()
                    )));
                }
                dict.set(index.clone(), value);
                Ok(())
            }
            other => Err(VmError::new(format!("{} 不支持下标赋值", other.kind()))),
        }
    }

    /// 成员读取：字典按键（键优先）、实例按自身字段。
    ///
    /// M3 仅覆盖数据成员；方法分派、嵌入提升与命名类型方法在后续里程碑接入。
    /// 从栈上的类对象与字段名/值对构造 Composite 实例。
    /// `expected_name` 仅用于 Ident 模型的既有静态类名校验；成员模型传 None，
    /// 因为成员名可能只是保存类值的字段名，不等于实际类名。
    fn new_composite_instance(
        &mut self,
        pair_count: usize,
        expected_name: Option<&str>,
    ) -> VmResult<()> {
        let class_obj = self.pop_operand()?;
        let Object::Class(class) = class_obj else {
            return Err(VmError::new(format!(
                "复合字面量目标不是模型，实际是 {}",
                class_obj.kind()
            )));
        };
        if let Some(class_name) = expected_name {
            if class.name != class_name {
                return Err(VmError::new(format!(
                    "复合字面量模型不匹配：期望 {class_name}，实际 {}",
                    class.name
                )));
            }
        }
        // 栈上自下而上为 字段名、字段值 交替，先整体弹出再恢复顺序。
        let raw = self.pop_args(pair_count * 2)?;
        let mut provided: HashMap<String, Object> = HashMap::new();
        let mut i = 0;
        while i < raw.len() {
            let value = raw[i + 1].clone();
            let name = match &raw[i] {
                Object::Str(s) => s.to_string(),
                other => {
                    return Err(VmError::new(format!(
                        "复合字面量字段名必须是字符串，实际是 {}",
                        other.kind()
                    )))
                }
            };
            provided.insert(name, value);
            i += 2;
        }
        let inst = self.new_zero_instance(&class)?;
        // 按复合字面量给出的字段名写入：自身字段直接写，嵌入字段经
        // set_field_value 沿嵌入链提升解析，嵌入实例则整体替换。
        for (name, value) in provided.drain() {
            inst.set_field_value(&name, value).map_err(VmError::new)?;
        }
        self.stack.push(Object::Instance(inst));
        Ok(())
    }

    /// 构造模型的零值实例：自身字段置空，并为嵌入模型递归建立子实例（嵌入里程碑启用）。
    fn new_zero_instance(
        &self,
        class: &Rc<fan_object::Class>,
    ) -> VmResult<Rc<fan_object::Instance>> {
        let inst = Rc::new(fan_object::Instance::new(class.clone()));
        for field in &class.fields {
            inst.set(field.name.clone(), Object::Nil);
        }
        for embed in &class.embeds {
            let child = self.new_zero_instance(embed)?;
            inst.embeds.borrow_mut().push(child);
        }
        Ok(inst)
    }

    /// 沿模型自身与嵌入链查找字节码方法，返回 (模块, 函数索引)。
    /// 与字段提升一致：自身优先，再按嵌入声明顺序深度遍历；命中第一个即返回。
    fn resolve_method(&self, class: &Rc<fan_object::Class>, name: &str) -> Option<(ModuleId, u16)> {
        let tables = self.method_tables.borrow();
        if let Some(target) = tables.method.get(&(class.name.clone(), name.to_string())) {
            return Some((target.module_id, target.fn_index));
        }
        for embed in &class.embeds {
            if let Some(entry) = self.resolve_method(embed, name) {
                return Some(entry);
            }
        }
        None
    }

    /// 判断值是否属于指定类型名。与 tree 求值器 `value_is_type` 规则对齐：
    /// 基本类型按运行时类型标识；空值满足 空/错误 及任意接口；模型按类名与嵌入链；
    /// 接口按结构化方法满足判定。
    fn value_is_type(&self, value: &Object, type_name: &str) -> bool {
        if let Some(kind) = fan_object::primitive_kind_from_name(type_name) {
            return fan_object::runtime_type_name(value) == kind;
        }
        if matches!(value, Object::Nil) {
            if matches!(type_name, "空" | "错误") {
                return true;
            }
            return match self.runtime.borrow().lookup_interface(type_name) {
                Some(iface) => self.interface_satisfied(&iface, value),
                None => false,
            };
        }
        // 自定义命名类型：身份严格一致。
        if value.type_name().as_deref() == Some(type_name) {
            return true;
        }
        // 命名类型（含联合）：联合按任一成员满足，单类型按底层基本类型判定。
        if let Some(nt) = self.runtime.borrow().lookup_named_type(type_name).cloned() {
            let inner = value.unwrap_named();
            return nt.base_type.0.split('|').any(|m| {
                fan_object::primitive_kind_from_name(m)
                    .map(|k| fan_object::runtime_type_name(&inner) == k)
                    .unwrap_or(false)
            });
        }
        if let Object::Instance(inst) = value {
            if inst.class.name == type_name || inst.class.has_embed(type_name) {
                return true;
            }
        }
        match self.runtime.borrow().lookup_interface(type_name) {
            Some(iface) => self.interface_satisfied(&iface, value),
            None => false,
        }
    }

    /// 结构化接口满足判定：值（穿透命名类型）拥有接口要求的全部方法且签名兼容。
    /// 空值满足任何接口（由调用方先短路处理）。
    fn interface_satisfied(&self, iface: &fan_object::Interface, value: &Object) -> bool {
        if iface.methods.is_empty() || matches!(value, Object::Nil) {
            return true;
        }
        let checked = value.unwrap_named();
        let checked = &checked;
        for (name, want) in &iface.methods {
            let Some(got) = self.method_signature(checked, name) else {
                return false;
            };
            if !self.signature_compatible(want, &got) {
                return false;
            }
        }
        true
    }

    /// 取某值上指定方法的实现签名（参数类型列表、返回类型列表），无此方法返回 None。
    /// 模型方法经方法表定位到字节码函数块；基本类型经扩展方法表定位。
    fn method_signature(&self, value: &Object, name: &str) -> Option<(Vec<String>, Vec<String>)> {
        let entry = match value {
            Object::Instance(inst) => self.resolve_method(&inst.class, name),
            other => {
                let kind = fan_object::runtime_type_name(other).to_string();
                self.method_tables
                    .borrow()
                    .primitive
                    .get(&(kind, name.to_string()))
                    .map(|t| (t.module_id, t.fn_index))
            }
        };
        let (module_id, fn_index) = entry?;
        let module = self.modules.borrow();
        let module = module.get(&module_id)?;
        let func = module.functions.get(fn_index as usize)?;
        // 方法的 param_types 首项是隐式接收者 自己（any），接口比对不含接收者，去掉。
        let mut params = func.param_types.clone();
        if !params.is_empty() {
            params.remove(0);
        }
        Some((params, func.return_types.clone()))
    }

    /// 比对接口方法签名与实现签名是否兼容；实现方完全未标注时只比较参数数量。
    fn signature_compatible(
        &self,
        want: &fan_ast::InterfaceMethodSig,
        got: &(Vec<String>, Vec<String>),
    ) -> bool {
        let (got_params, got_returns) = got;
        let want_params = &want.params;
        let impl_fully_untyped =
            got_params.iter().all(|t| t.is_empty()) && got_returns.iter().all(String::is_empty);
        if impl_fully_untyped {
            return got_params.len() == want_params.len();
        }
        if got_params.len() != want_params.len() {
            return false;
        }
        for (wp, gp) in want_params.iter().zip(got_params.iter()) {
            if wp.type_.is_any() || gp.is_empty() {
                continue;
            }
            if wp.type_.0 != *gp {
                return false;
            }
        }
        if want.return_types.is_empty() {
            return true;
        }
        if want.return_types.len() != got_returns.len() {
            return false;
        }
        for (wr, gr) in want.return_types.iter().zip(got_returns.iter()) {
            if wr.is_any() || gr.is_empty() {
                continue;
            }
            if wr.0 != *gr {
                return false;
            }
        }
        true
    }

    /// `值 转为 类型`：成功返回 (转换值, true)，失败返回 (空, false)。
    fn type_cast(&self, value: &Object, type_name: &str) -> (Object, bool) {
        // 目标是自定义命名类型：先身份一致直接返回，再按底层类型包装，失败返回 (空,假)。
        if let Some(nt) = self.runtime.borrow().lookup_named_type(type_name).cloned() {
            if value.type_name().as_deref() == Some(type_name) {
                return (value.clone(), true);
            }
            return match self.wrap_named_with(&nt, value) {
                Some(wrapped) => (wrapped, true),
                None => (Object::Nil, false),
            };
        }
        // 身份/结构化满足：模型、接口、基本类型同名等，直接原值返回。
        if self.value_is_type(value, type_name) {
            return (value.clone(), true);
        }
        // 基本类型间按值转换。
        if let Some(kind) = fan_object::primitive_kind_from_name(type_name) {
            if let Some(converted) = self.convert_primitive(value, kind) {
                return (converted, true);
            }
        }
        (Object::Nil, false)
    }

    /// 命名类型构造 `类型名(值)`：底层类型不满足时报错（对齐 tree convert_to_named）。
    fn wrap_named(&self, type_name: &str, value: &Object) -> VmResult<Object> {
        let nt = self
            .runtime
            .borrow()
            .lookup_named_type(type_name)
            .cloned()
            .ok_or_else(|| VmError::new(format!("未定义的类型 {type_name}")))?;
        self.wrap_named_with(&nt, value)
            .ok_or_else(|| VmError::new(format!("无法转换为 {type_name}")))
    }

    /// 按命名类型的底层成员校验后包装；联合类型接受任一成员，单类型要求底层种类匹配。
    fn wrap_named_with(&self, nt: &fan_object::NamedType, value: &Object) -> Option<Object> {
        let inner = value.unwrap_named();
        let ok = nt.base_type.0.split('|').any(|m| {
            fan_object::primitive_kind_from_name(m)
                .map(|k| fan_object::runtime_type_name(&inner) == k)
                .unwrap_or(false)
        });
        ok.then(|| Object::named(nt.name.clone(), inner))
    }

    /// 基本类型间的值转换，失败返回 None；与 tree 的 convert_to_primitive_kind 对齐。
    fn convert_primitive(&self, value: &Object, kind: &str) -> Option<Object> {
        let inner = value.unwrap_named();
        let v = &inner;
        if fan_object::runtime_type_name(v) == kind {
            return Some(v.clone());
        }
        match kind {
            "integer" => match v {
                Object::Float(f) => Some(Object::Int(*f as i64)),
                Object::Bool(b) => Some(Object::Int(if *b { 1 } else { 0 })),
                Object::Byte(b) => Some(Object::Int(*b as i64)),
                Object::Char(c) => Some(Object::Int(*c as i64)),
                Object::Str(s) => s.trim().parse::<i64>().ok().map(Object::Int),
                _ => None,
            },
            "float" => match v {
                Object::Int(i) => Some(Object::Float(*i as f64)),
                Object::Bool(b) => Some(Object::Float(if *b { 1.0 } else { 0.0 })),
                Object::Byte(b) => Some(Object::Float(*b as f64)),
                Object::Char(c) => Some(Object::Float(*c as i64 as f64)),
                Object::Str(s) => s.trim().parse::<f64>().ok().map(Object::Float),
                _ => None,
            },
            "string" => Some(Object::string(v.inspect())),
            "byte" => self
                .integer_like(v)
                .filter(|n| (0..=255).contains(n))
                .map(|n| Object::Byte(n as u8)),
            "char" => match v {
                Object::Int(i) => u32::try_from(*i)
                    .ok()
                    .and_then(char::from_u32)
                    .map(Object::Char),
                Object::Byte(b) => Some(Object::Char(*b as char)),
                _ => None,
            },
            "boolean" => match v {
                Object::Int(i) => Some(Object::Bool(*i != 0)),
                Object::Bool(_) => Some(v.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// 从整数族取值为 i64，供字节转换范围检查。
    fn integer_like(&self, value: &Object) -> Option<i64> {
        match value {
            Object::Int(i) => Some(*i),
            Object::Byte(b) => Some(*b as i64),
            Object::Char(c) => Some(*c as i64),
            Object::Bool(b) => Some(if *b { 1 } else { 0 }),
            _ => None,
        }
    }

    fn get_member(&mut self, object: &Object, name: &str) -> VmResult<Object> {
        // 自定义命名类型的方法优先于底层基本类型同名方法（对齐 tree 查找顺序）。
        if let Object::Named(named) = object {
            let target = self
                .method_tables
                .borrow()
                .named
                .get(&(named.type_name.clone(), name.to_string()))
                .cloned();
            if let Some(target) = target {
                return self.bind_method_target(object, name, &target);
            }
        }
        match object.unwrap_named() {
            Object::TagContext(ctx) => self.tag_context_member(&ctx, name),
            Object::Module(module) => module.borrow().exports.get(name).cloned().ok_or_else(|| {
                VmError::new(format!("模块 {} 没有公开成员 {name}", module.borrow().name))
            }),
            Object::Dict(dict) => {
                // 用户键优先：用户数据不应被内建成员遮蔽（对齐 tree 查找顺序）。
                if let Some(v) = dict.get(&Object::string(name)) {
                    return Ok(v);
                }
                // 键未命中，回退内建成员 长度/键/值。
                if let Some(builtin) = Self::dict_builtin(&dict, name) {
                    return Ok(builtin);
                }
                // 仍未命中，尝试扩展方法；没有则报与 tree 同构的键错误。
                if let Some(target) =
                    self.lookup_primitive_target(&Object::Dict(dict.clone()), name)
                {
                    return self.bind_method_target(object, name, &target);
                }
                Err(VmError::new(format!("字典不存在键 {name}")))
            }
            Object::Error(cell) => self.error_member(&cell.borrow(), name),
            Object::Instance(inst) => {
                // 嵌入子实例优先（如 w.动物），再做沿嵌入链的字段提升查找。
                if let Some(embed) = inst.embed_by_name(name) {
                    return Ok(Object::Instance(embed));
                }
                let resolution = inst.resolve_field(name, &inst);
                if resolution.ambiguous {
                    return Err(VmError::new(format!(
                        "{} 的字段 {name} 在嵌入链中有歧义",
                        inst.class.name
                    )));
                }
                if let Some(v) = resolution.value {
                    return Ok(v);
                }
                // 字段未命中，尝试字节码方法：先查自身模型，再沿嵌入链提升查找。
                if let Some((module_id, fn_index)) = self.resolve_method(&inst.class, name) {
                    let target = MethodTarget {
                        module_id,
                        fn_index,
                        closure: None,
                    };
                    return self.bind_method_target(object, name, &target);
                }
                Err(VmError::new(format!(
                    "{} 没有字段或方法 {name}",
                    inst.class.name
                )))
            }
            Object::Array(arr) => {
                // 内建成员优先（长度/反转），未命中再查扩展方法。
                if let Some(builtin) = Self::array_builtin(&arr, name) {
                    return Ok(builtin);
                }
                let arr_obj = Object::Array(arr.clone());
                if let Some(target) = self.lookup_primitive_target(&arr_obj, name) {
                    return self.bind_method_target(object, name, &target);
                }
                Err(VmError::new(format!("{} 不支持成员访问", arr_obj.kind())))
            }
            other => {
                // 基本类型（字符串/整数等）：无内建成员，直接查扩展方法表，
                // 命中则构造绑定当前接收者的方法闭包。
                if let Some(target) = self.lookup_primitive_target(&other, name) {
                    return self.bind_method_target(object, name, &target);
                }
                Err(VmError::new(format!("{} 不支持成员访问", other.kind())))
            }
        }
    }

    /// 在基本类型扩展方法表中按运行时类型标识查找目标。
    fn lookup_primitive_target(&self, value: &Object, name: &str) -> Option<MethodTarget> {
        let kind = fan_object::runtime_type_name(value).to_string();
        self.method_tables
            .borrow()
            .primitive
            .get(&(kind, name.to_string()))
            .cloned()
    }

    /// 以持久闭包（或按帧回退）解析 upvalue，构造绑定接收者的方法闭包。
    fn bind_method_target(
        &mut self,
        receiver: &Object,
        name: &str,
        target: &MethodTarget,
    ) -> VmResult<Object> {
        let upvalues = self.resolve_method_upvalues(target)?;
        let bound = self.functions.borrow_mut().make_bound_method(
            target.module_id,
            target.fn_index,
            name,
            receiver.clone(),
            upvalues,
        );
        Ok(bound)
    }

    /// 数组内建成员：`长度` 与 `反转`（倒序后的新数组，不改原数组），对齐 tree `array_builtin`。
    fn array_builtin(arr: &fan_object::FanArray, name: &str) -> Option<Object> {
        match name {
            "长度" => Some(Object::int(arr.len() as i64)),
            "反转" => Some(Object::array(
                arr.elements().into_iter().rev().collect::<Vec<_>>(),
            )),
            _ => None,
        }
    }

    /// 字典内建成员：`长度`/`键`/`值`，对齐 tree `dict_builtin`。
    fn dict_builtin(dict: &fan_object::FanDict, name: &str) -> Option<Object> {
        match name {
            "长度" => Some(Object::int(dict.len() as i64)),
            "键" => Some(Object::array(dict.keys())),
            "值" => Some(Object::array(
                dict.keys().iter().filter_map(|k| dict.get(k)).collect(),
            )),
            _ => None,
        }
    }

    /// 标签上下文成员：`标签`、`当前实现`、`替换实现`（对齐 tree tag_context_member）。
    /// `替换实现` 返回一个内建函数，处理器调用它即把新实现写回上下文，VM 回调结束后读取。
    fn tag_context_member(&mut self, ctx: &Rc<TagContextValue>, name: &str) -> VmResult<Object> {
        match name {
            "标签" | "Tag" => Ok(ctx.tag()),
            "当前实现" => Ok(ctx.current()),
            "替换实现" => {
                let ctx = Rc::clone(ctx);
                let func = Builtin::new(
                    "替换实现",
                    Some(1),
                    Rc::new(move |_rt, args| {
                        let Some(first) = args.into_iter().next() else {
                            return Err("替换实现 需要 1 个参数".to_string());
                        };
                        match first {
                            Object::Func(f) => {
                                ctx.replace(f);
                                Ok(vec![Object::Nil])
                            }
                            other => Err(format!(
                                "替换实现 的参数必须是可调用对象，实际 {}",
                                other.kind()
                            )),
                        }
                    }),
                );
                Ok(Object::Builtin(Rc::new(func)))
            }
            _ => Err(VmError::new(format!("标签上下文没有成员 {name}"))),
        }
    }

    /// 错误对象成员：与树遍历求值器 `error_member` 保持一致。
    fn error_member(&self, err: &fan_object::ErrorValue, name: &str) -> VmResult<Object> {
        match name {
            "消息" => Ok(Object::string(err.message.clone())),
            "错误码" | "码" => Ok(Object::string(err.code.clone())),
            "详情" => match &err.details {
                Some(d) => Ok(Object::Dict(d.clone())),
                None => Ok(Object::Dict(fan_object::FanDict::new())),
            },
            "原因" => match &err.cause {
                Some(cause) => Ok(Object::Error(Rc::new(RefCell::new((**cause).clone())))),
                None => Ok(Object::Nil),
            },
            "调用栈" => {
                let frames: Vec<Object> = err
                    .stack
                    .iter()
                    .map(|f| {
                        let mut d = fan_object::FanDict::new();
                        d.set(Object::string("函数"), Object::string(f.function.clone()));
                        d.set(Object::string("文件"), Object::string(f.file.clone()));
                        d.set(Object::string("行"), Object::int(f.line as i64));
                        d.set(Object::string("列"), Object::int(f.column as i64));
                        Object::Dict(d)
                    })
                    .collect();
                Ok(Object::array(frames))
            }
            "追踪" => Ok(Object::string(err.trace())),
            _ => Err(VmError::new(format!("错误 没有成员 {name}"))),
        }
    }

    /// 成员写入：字典按键写入、实例写自身字段。
    fn set_member(&self, object: &Object, name: &str, value: Object) -> VmResult<()> {
        match object.unwrap_named() {
            Object::Module(module) => {
                module.borrow_mut().set(name, value);
                Ok(())
            }
            Object::Dict(mut dict) => {
                dict.set(Object::string(name), value);
                Ok(())
            }
            Object::Instance(inst) => inst.set_field_value(name, value).map_err(VmError::new),
            other => Err(VmError::new(format!("{} 不支持字段赋值", other.kind()))),
        }
    }

    /// 切片：边界为 Nil 时取默认（下界 0、上界长度），并按树遍历语义 clamp。
    fn get_slice(&self, target: &Object, low: &Object, high: &Object) -> VmResult<Object> {
        let len = match target.unwrap_named() {
            Object::Array(a) => a.len() as i64,
            Object::Str(s) => s.chars().count() as i64,
            other => return Err(VmError::new(format!("{} 不支持切片", other.kind()))),
        };
        let low = match low {
            Object::Nil => 0,
            v => v
                .as_int()
                .ok_or_else(|| VmError::new("切片下界必须是整数"))?,
        };
        let high = match high {
            Object::Nil => len,
            v => v
                .as_int()
                .ok_or_else(|| VmError::new("切片上界必须是整数"))?,
        };
        let low = low.clamp(0, len);
        let high = high.clamp(low, len);
        match target.unwrap_named() {
            Object::Array(a) => {
                let mut out = Vec::new();
                for i in low..high {
                    if let Some(v) = a.get(i as usize) {
                        out.push(v);
                    }
                }
                Ok(Object::array(out))
            }
            Object::Str(s) => {
                let out: String = s
                    .chars()
                    .skip(low as usize)
                    .take((high - low) as usize)
                    .collect();
                Ok(Object::string(out))
            }
            _ => unreachable!("切片目标已在前面校验"),
        }
    }

    /// 遍历循环步进：按类型标签推进计数器，把下一轮元素/序号绑定到槽位，
    /// 并在栈顶压入“是否还有下一轮”的布尔值。
    fn for_step(
        &mut self,
        tag: u8,
        iter_slot: usize,
        counter_slot: usize,
        elem_slot: usize,
        index_slot: usize,
    ) -> VmResult<()> {
        let base = self.frames.last().expect("帧存在").slot_base;
        let iterable = self.slot(base, iter_slot);
        // 动态标签：编译期未知类型，按运行期实际对象解析为具体标签。
        let tag = if tag == fan_code::opcode::FOR_TAG_DYNAMIC {
            match iterable {
                Object::Array(_) => fan_code::opcode::FOR_TAG_ARRAY,
                Object::Str(_) => fan_code::opcode::FOR_TAG_STRING,
                Object::Dict(_) => fan_code::opcode::FOR_TAG_DICT,
                _ => {
                    return Err(VmError::new(format!(
                        "对象不可遍历，实际类型是 {}",
                        iterable.kind()
                    )))
                }
            }
        } else {
            tag
        };
        let counter = self.slot(base, counter_slot).as_int().unwrap_or(0);
        let has_more = match tag {
            fan_code::opcode::FOR_TAG_ARRAY => {
                let Object::Array(arr) = iterable else {
                    return Err(VmError::new(format!(
                        "遍历目标应为数组，实际是 {}",
                        iterable.kind()
                    )));
                };
                let has_more = (counter as usize) < arr.len();
                if has_more {
                    let idx = counter as usize;
                    self.set_slot(base, elem_slot, arr.get(idx).unwrap_or(Object::Nil));
                    if (index_slot as u16) != fan_code::opcode::FOR_NO_INDEX_SLOT {
                        self.set_slot(base, index_slot, Object::Int(counter));
                    }
                    self.set_slot(base, counter_slot, Object::Int(counter + 1));
                }
                has_more
            }
            fan_code::opcode::FOR_TAG_STRING => {
                let Object::Str(text) = iterable else {
                    return Err(VmError::new(format!(
                        "遍历目标应为字符串，实际是 {}",
                        iterable.kind()
                    )));
                };
                let chars: Vec<String> = text.chars().map(|c| c.to_string()).collect();
                let has_more = (counter as usize) < chars.len();
                if has_more {
                    let idx = counter as usize;
                    self.set_slot(base, elem_slot, Object::string(chars[idx].clone()));
                    if (index_slot as u16) != fan_code::opcode::FOR_NO_INDEX_SLOT {
                        self.set_slot(base, index_slot, Object::Int(counter));
                    }
                    self.set_slot(base, counter_slot, Object::Int(counter + 1));
                }
                has_more
            }
            fan_code::opcode::FOR_TAG_DICT => {
                let Object::Dict(dict) = iterable else {
                    return Err(VmError::new(format!(
                        "遍历目标应为字典，实际是 {}",
                        iterable.kind()
                    )));
                };
                let keys = dict.keys();
                let has_more = (counter as usize) < keys.len();
                if has_more {
                    let idx = counter as usize;
                    let key = keys[idx].clone();
                    let value = dict.get(&key).unwrap_or(Object::Nil);
                    // 双变量时首槽绑定键、次槽绑定值；单变量（序号槽为哨兵）
                    // 仅元素槽绑定值。
                    if (index_slot as u16) == fan_code::opcode::FOR_NO_INDEX_SLOT {
                        self.set_slot(base, elem_slot, value);
                    } else {
                        self.set_slot(base, elem_slot, key);
                        self.set_slot(base, index_slot, value);
                    }
                    self.set_slot(base, counter_slot, Object::Int(counter + 1));
                }
                has_more
            }
            other => return Err(VmError::new(format!("未知遍历类型标签：{other}"))),
        };
        self.stack.push(Object::Bool(has_more));
        Ok(())
    }

    fn pop_args(&mut self, argc: usize) -> VmResult<Vec<Object>> {
        if self.stack.len() < argc {
            return Err(VmError::new("实参个数超过值栈深度"));
        }
        let at = self.stack.len() - argc;
        Ok(self.stack.split_off(at))
    }

    /// 弹出标记栈顶边界，返回自该边界起压入的实参个数（用于展开调用的运行期计数）。
    fn take_marked_count(&mut self) -> VmResult<usize> {
        let mark = self
            .marks
            .pop()
            .ok_or_else(|| VmError::new("展开调用缺少配对的压入标记"))?;
        if mark > self.stack.len() {
            return Err(VmError::new("调用标记超出值栈深度"));
        }
        Ok(self.stack.len() - mark)
    }

    fn pop_operand(&mut self) -> VmResult<Object> {
        self.stack
            .pop()
            .ok_or_else(|| VmError::new("运算时值栈操作数不足"))
    }

    fn string_const(&self, chunk: &Chunk, idx: usize) -> VmResult<String> {
        match chunk.constants.get(idx) {
            Some(fan_code::ConstValue::Str(s)) => Ok(s.clone()),
            other => Err(VmError::new(format!(
                "常量 {idx} 不是字符串，实际为 {other:?}"
            ))),
        }
    }

    fn read_u8(&mut self, chunk: &Chunk) -> VmResult<u8> {
        let frame = self.frames.last_mut().expect("帧存在");
        let value = *chunk
            .code
            .get(frame.ip)
            .ok_or_else(|| VmError::new("读取 u8 操作数时指令流结束"))?;
        frame.ip += 1;
        Ok(value)
    }

    fn read_u16(&mut self, chunk: &Chunk) -> VmResult<u16> {
        let frame = self.frames.last_mut().expect("帧存在");
        let bytes = chunk
            .code
            .get(frame.ip..frame.ip + 2)
            .ok_or_else(|| VmError::new("读取 u16 操作数时指令流结束"))?;
        frame.ip += 2;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32(&mut self, chunk: &Chunk) -> VmResult<u32> {
        let frame = self.frames.last_mut().expect("帧存在");
        let bytes = chunk
            .code
            .get(frame.ip..frame.ip + 4)
            .ok_or_else(|| VmError::new("读取 u32 操作数时指令流结束"))?;
        frame.ip += 4;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn decorate(&self, _chunk: &Chunk, err: VmError) -> VmError {
        err
    }
}

/// 真值规则与树遍历求值器一致：只有 `假` 与 `空` 为假，其余皆真。
fn is_truthy(value: &Object) -> bool {
    !matches!(value, Object::Nil | Object::Bool(false))
}

/// 是否为可调用值：字节码函数（Object::Func）或原生内建。
fn is_callable(value: &Object) -> bool {
    matches!(value, Object::Func(_) | Object::Builtin(_))
}
