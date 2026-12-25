//! 后端中立的模块绑定分析。
//!
//! 只回答源码名字在当前编译点指向哪种逻辑关系，不分配物理槽位或 upvalue
//! 索引，也不查询 Runtime、模块导出表或原生注册表。当前字节码降级器不依赖它。

use fan_ast::Position;

use crate::node::{HirExpr, HirProgram, HirStmt, HirSwitchKind, HirTopItem};

/// 调用方提供的逻辑模块 ID，不等同于导入路径或 VM ModuleId。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct AnalysisModuleId(pub u32);

macro_rules! id_type {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name {
            /// 分析模块。
            pub module: AnalysisModuleId,
            /// 模块内递增序号。
            pub index: u32,
        }
    };
}

id_type!(
    DeclarationId,
    "一次源码声明的身份；复用存储的新声明也有独立 ID。"
);
id_type!(BindingId, "逻辑词法/根作用域关系的身份，不是物理槽号。");
id_type!(ReferenceId, "一个名字站点在本次模块分析中的序号。");
id_type!(ScopeId, "分析器建立的逻辑作用域序号。");

/// 声明种类。方法、类型和接口不一定有入口值绑定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingKind {
    RootFunction,
    RootValue,
    Import,
    Parameter,
    Receiver,
    Local,
    ForElement,
    ForIndex,
    Class,
    Interface,
    InterfaceMethod,
    InterfaceParameter,
    Method,
    ExtensionMethod,
    NamedType,
}

/// 名字访问方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    ReadWrite,
    Call,
}

/// 一条源码声明及其可选的值绑定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub id: DeclarationId,
    pub name: String,
    pub kind: BindingKind,
    pub pos: Position,
    pub scope: Option<ScopeId>,
    pub binding: Option<BindingId>,
    pub exported: bool,
    pub native_spec: Option<String>,
    /// 是否存在普通模块入口值绑定。native 仅预占根名字，方法/类型没有入口值。
    pub entry_value: bool,
}

/// 一个实际逻辑绑定。多个声明可能按既有复用规则指向同一 BindingId。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub id: BindingId,
    pub name: String,
    pub kind: BindingKind,
    pub declaration: DeclarationId,
    pub scope: ScopeId,
    pub root: bool,
    /// 导入别名的静态模块路径；其他绑定为 None。
    pub import_path: Option<String>,
}

/// 逻辑作用域；只保存父子关系，不保存槽位。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRecord {
    pub id: ScopeId,
    pub parent: Option<ScopeId>,
    pub function_depth: usize,
    /// 按可见声明顺序记录的名字与逻辑绑定；复用声明不重复追加。
    pub entries: Vec<(String, BindingId)>,
}

/// 名字解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// 当前函数作用域链或模块根中的绑定；captured 表示跨函数捕获。
    Resolved {
        binding: BindingId,
        access: Access,
        captured: bool,
    },
    /// 未命中 local/capture。读可能来自 globals/imported/Runtime；写只写全局。
    RuntimeFallback { access: Access },
    /// Through 或普通 Member 的远端成员，不猜测其本地目标。
    ImportedMember {
        import: Option<BindingId>,
        module_name: String,
        path: Option<String>,
        member: String,
    },
    /// 显式 native 别名在普通 Call 中优先于同名局部。
    NativeAlias { binding: BindingId, spec: String },
    /// 特殊控制流或命名类型构造。
    SpecialCall { name: String, kind: SpecialCallKind },
    /// 方法、字段、mixfix 等运行期分派名字。
    DynamicMember { member: String },
}

/// 不经过普通变量 callee 分派的特殊调用类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialCallKind {
    Recover,
    Throw,
    NamedTypeConstruction,
}

/// 一条名字引用记录。Position 不是唯一键，唯一性由 id 保证。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameReference {
    pub id: ReferenceId,
    pub name: String,
    pub pos: Position,
    pub resolution: Resolution,
}

/// 一个模块的确定性分析结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BindingAnalysis {
    pub module: AnalysisModuleId,
    pub declarations: Vec<Declaration>,
    pub bindings: Vec<Binding>,
    pub scopes: Vec<ScopeRecord>,
    pub references: Vec<NameReference>,
}

impl BindingAnalysis {
    pub fn declaration(&self, id: DeclarationId) -> Option<&Declaration> {
        self.declarations.get(id.index as usize)
    }

    pub fn binding(&self, id: BindingId) -> Option<&Binding> {
        self.bindings.get(id.index as usize)
    }

    /// 返回同一源码名字的全部声明，供诊断同名重载/复用，不做 last-wins。
    pub fn declarations_named<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a Declaration> {
        self.declarations.iter().filter(move |d| d.name == name)
    }
}

/// 损坏或不一致 HIR 的分析错误；不是运行时未定义名字错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingAnalysisError {
    pub message: String,
    pub pos: Option<Position>,
}

impl BindingAnalysisError {
    fn new(message: impl Into<String>, pos: Position) -> Self {
        Self {
            message: message.into(),
            pos: Some(pos),
        }
    }
}

impl std::fmt::Display for BindingAnalysisError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.pos {
            Some(pos) => write!(f, "{}:{}: {}", pos.line, pos.column, self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for BindingAnalysisError {}

pub type AnalysisResult<T> = Result<T, BindingAnalysisError>;

#[derive(Debug, Clone)]
struct Scope {
    id: ScopeId,
    function_depth: usize,
    entries: Vec<(String, BindingId)>,
}

#[derive(Debug, Clone)]
struct Context {
    scopes: Vec<Scope>,
    /// 当前函数 own scope 在 scopes 中的起点；此前是父函数/根快照。
    own_start: usize,
    named_types: Vec<String>,
}

impl Context {
    fn root(scope: Scope, named_types: Vec<String>) -> Self {
        Self {
            scopes: vec![scope],
            own_start: 0,
            named_types,
        }
    }

    fn lookup(&self, name: &str) -> Option<(BindingId, bool)> {
        let own_start = self.own_start;
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            if let Some((_, id)) = scope.entries.iter().rev().find(|(n, id)| {
                let _ = id;
                n == name
            }) {
                return Some((*id, depth < own_start));
            }
        }
        None
    }

    fn declare_reusing_own(
        &mut self,
        name: &str,
        make: impl FnOnce(ScopeId, bool) -> BindingId,
    ) -> BindingId {
        for scope in self.scopes[self.own_start..].iter().rev() {
            if let Some((_, id)) = scope.entries.iter().rev().find(|(n, _)| n == name) {
                return *id;
            }
        }
        let scope = self.scopes.last_mut().expect("上下文至少有一个作用域");
        let root = scope.function_depth == 0;
        let id = make(scope.id, root);
        scope.entries.push((name.to_string(), id));
        id
    }

    fn declare_new(
        &mut self,
        name: &str,
        make: impl FnOnce(ScopeId, bool) -> BindingId,
    ) -> BindingId {
        let scope = self.scopes.last_mut().expect("上下文至少有一个作用域");
        let root = scope.function_depth == 0;
        let id = make(scope.id, root);
        scope.entries.push((name.to_string(), id));
        id
    }

    fn push_block(&mut self, make_scope: impl FnOnce(Option<ScopeId>, usize) -> ScopeId) {
        let parent = self.scopes.last().expect("至少一个作用域");
        let id = make_scope(Some(parent.id), parent.function_depth);
        self.scopes.push(Scope {
            id,
            function_depth: parent.function_depth,
            entries: Vec::new(),
        });
    }

    fn pop_block(&mut self) {
        if self.scopes.len() > self.own_start + 1 {
            self.scopes.pop();
        }
    }
}

struct Analyzer<'p> {
    program: &'p HirProgram,
    module: AnalysisModuleId,
    analysis: BindingAnalysis,
    native_aliases: Vec<(String, BindingId, String)>,
    through_modules: Vec<String>,
}

/// 分析一个已成功降级的模块。不会因未知全局、导入成员或动态方法而失败。
pub fn analyze_bindings(
    program: &HirProgram,
    module: AnalysisModuleId,
) -> AnalysisResult<BindingAnalysis> {
    let mut analyzer = Analyzer {
        program,
        module,
        analysis: BindingAnalysis {
            module,
            ..BindingAnalysis::default()
        },
        native_aliases: Vec::new(),
        through_modules: Vec::new(),
    };
    analyzer.run()?;
    Ok(analyzer.analysis)
}

impl<'p> Analyzer<'p> {
    fn next_declaration(&self) -> DeclarationId {
        DeclarationId {
            module: self.module,
            index: self.analysis.declarations.len() as u32,
        }
    }

    fn next_binding(&mut self) -> BindingId {
        BindingId {
            module: self.module,
            index: self.analysis.bindings.len() as u32,
        }
    }

    fn next_reference(&mut self) -> ReferenceId {
        ReferenceId {
            module: self.module,
            index: self.analysis.references.len() as u32,
        }
    }

    fn next_scope(&mut self) -> ScopeId {
        ScopeId {
            module: self.module,
            index: self.analysis.scopes.len() as u32,
        }
    }

    fn add_declaration(
        &mut self,
        name: &str,
        kind: BindingKind,
        pos: Position,
        exported: bool,
        native_spec: Option<String>,
    ) -> DeclarationId {
        let id = self.next_declaration();
        self.analysis.declarations.push(Declaration {
            id,
            name: name.to_string(),
            kind,
            pos,
            scope: None,
            binding: None,
            exported,
            native_spec,
            entry_value: false,
        });
        id
    }

    fn attach_binding(
        &mut self,
        declaration: DeclarationId,
        scope: ScopeId,
        root: bool,
    ) -> BindingId {
        let name = self.analysis.declarations[declaration.index as usize]
            .name
            .clone();
        let kind = self.analysis.declarations[declaration.index as usize].kind;
        let id = self.next_binding();
        self.analysis.bindings.push(Binding {
            id,
            name: name.clone(),
            kind,
            declaration,
            scope,
            root,
            import_path: None,
        });
        let declaration = &mut self.analysis.declarations[declaration.index as usize];
        if declaration.scope.is_none() {
            declaration.scope = Some(scope);
        }
        self.analysis.scopes[scope.index as usize]
            .entries
            .push((name, id));
        id
    }

    fn note_declaration_scope(&mut self, declaration: DeclarationId, scope: ScopeId) {
        self.analysis.declarations[declaration.index as usize].scope = Some(scope);
    }

    fn bind_declaration(&mut self, declaration: DeclarationId, binding: BindingId) {
        let root = self
            .analysis
            .binding(binding)
            .expect("刚建立的绑定应存在")
            .root;
        let decl = &mut self.analysis.declarations[declaration.index as usize];
        decl.binding = Some(binding);
        // native 函数只预占根名字，不发 MakeClosure；native 模型仍会 BindClass
        // 并 StoreLocal，因此不能仅凭 native_spec 否定所有声明的入口值。
        decl.entry_value =
            root && !(decl.kind == BindingKind::RootFunction && decl.native_spec.is_some());
    }

    fn record_reference(&mut self, name: &str, pos: Position, resolution: Resolution) {
        let id = self.next_reference();
        self.analysis.references.push(NameReference {
            id,
            name: name.to_string(),
            pos,
            resolution,
        });
    }

    fn is_exported(&self, name: &str) -> bool {
        self.program.exports.iter().any(|n| n == name)
    }

    fn validate_top_order(&self) -> AnalysisResult<()> {
        let mut functions = vec![false; self.program.functions.len()];
        let mut classes = vec![false; self.program.classes.len()];
        let mut interfaces = vec![false; self.program.interfaces.len()];
        let mut methods = vec![false; self.program.methods.len()];
        let mut extensions = vec![false; self.program.extension_methods.len()];
        let mut named_types = vec![false; self.program.named_types.len()];
        let mut entries = vec![false; self.program.entry.len()];
        let check = |seen: &mut [bool], index: usize, kind: &str| -> AnalysisResult<()> {
            let Some(slot) = seen.get_mut(index) else {
                return Err(BindingAnalysisError::new(
                    format!("{kind}[{index}] 不存在"),
                    Position::new(0, 0),
                ));
            };
            if *slot {
                return Err(BindingAnalysisError::new(
                    format!("top_order 重复引用 {kind}[{index}]"),
                    Position::new(0, 0),
                ));
            }
            *slot = true;
            Ok(())
        };
        for item in &self.program.top_order {
            match item {
                HirTopItem::Function { name, func_index } => {
                    check(&mut functions, *func_index, "functions")?;
                    if let Some(function) = self.program.functions.get(*func_index) {
                        if &function.name != name {
                            return Err(BindingAnalysisError::new(
                                format!(
                                    "functions[{func_index}] 的名字 {:?} 与 top_order 名字 {name:?} 不一致",
                                    function.name
                                ),
                                function.pos,
                            ));
                        }
                    }
                }
                HirTopItem::Class { class_index } => check(&mut classes, *class_index, "classes")?,
                HirTopItem::Interface { interface_index } => {
                    check(&mut interfaces, *interface_index, "interfaces")?
                }
                HirTopItem::Method { method_index } => {
                    check(&mut methods, *method_index, "methods")?
                }
                HirTopItem::ExtensionMethod {
                    extension_method_index,
                } => check(
                    &mut extensions,
                    *extension_method_index,
                    "extension_methods",
                )?,
                HirTopItem::NamedType { named_type_index } => {
                    check(&mut named_types, *named_type_index, "named_types")?
                }
                HirTopItem::Entry(index) => check(&mut entries, *index, "entry")?,
            }
        }
        for (kind, seen) in [
            ("functions", &functions),
            ("classes", &classes),
            ("interfaces", &interfaces),
            ("methods", &methods),
            ("extension_methods", &extensions),
            ("named_types", &named_types),
            ("entry", &entries),
        ] {
            if let Some(index) = seen.iter().position(|seen| !seen) {
                return Err(BindingAnalysisError::new(
                    format!("{kind}[{index}] 未在 top_order 中登记"),
                    Position::new(0, 0),
                ));
            }
        }
        Ok(())
    }

    fn run(&mut self) -> AnalysisResult<()> {
        self.validate_top_order()?;
        let root_scope = self.next_scope();
        self.analysis.scopes.push(ScopeRecord {
            id: root_scope,
            parent: None,
            function_depth: 0,
            entries: Vec::new(),
        });
        let mut root = Context::root(
            Scope {
                id: root_scope,
                function_depth: 0,
                entries: Vec::new(),
            },
            Vec::new(),
        );

        // 与后端一致：全部顶层函数先占根名字，后续 Entry 中的变量再按编译点可见。
        for function in &self.program.functions {
            let decl = self.add_declaration(
                &function.name,
                BindingKind::RootFunction,
                function.pos,
                self.is_exported(&function.name),
                function.native.as_ref().map(|n| n.spec.clone()),
            );
            let binding = root.declare_reusing_own(&function.name, |scope, root| {
                self.attach_binding(decl, scope, root)
            });
            self.bind_declaration(decl, binding);
            if let Some(spec) = function.native.as_ref().map(|n| n.spec.clone()) {
                self.native_aliases
                    .push((function.name.clone(), binding, spec));
            }
            self.note_declaration_scope(decl, root.scopes.last().expect("根作用域").id);
        }

        let mut seen_entries = vec![false; self.program.entry.len()];
        for item in &self.program.top_order {
            match item {
                HirTopItem::Function { func_index, .. } => {
                    let function = self.program.functions.get(*func_index).ok_or_else(|| {
                        BindingAnalysisError::new(
                            format!("functions[{func_index}] 不存在"),
                            self.program
                                .functions
                                .first()
                                .map(|f| f.pos)
                                .unwrap_or_default(),
                        )
                    })?;
                    self.analyze_function(function, &root, None)?;
                    self.analyze_tags(&function.tags, &root)?;
                }
                HirTopItem::Class { class_index } => {
                    let class = self.program.classes.get(*class_index).ok_or_else(|| {
                        BindingAnalysisError::new(
                            format!("classes[{class_index}] 不存在"),
                            Default::default(),
                        )
                    })?;
                    self.analyze_class(class, &mut root)?;
                }
                HirTopItem::Interface { interface_index } => {
                    let interface =
                        self.program
                            .interfaces
                            .get(*interface_index)
                            .ok_or_else(|| {
                                BindingAnalysisError::new(
                                    format!("interfaces[{interface_index}] 不存在"),
                                    Default::default(),
                                )
                            })?;
                    let decl = self.add_declaration(
                        &interface.name,
                        BindingKind::Interface,
                        interface.pos,
                        self.is_exported(&interface.name),
                        None,
                    );
                    let binding = root.declare_reusing_own(&interface.name, |scope, is_root| {
                        self.attach_binding(decl, scope, is_root)
                    });
                    self.bind_declaration(decl, binding);
                    for method in &interface.methods {
                        let method_decl = self.add_declaration(
                            &method.name,
                            BindingKind::InterfaceMethod,
                            method.pos,
                            false,
                            None,
                        );
                        self.analysis.declarations[method_decl.index as usize].entry_value = false;
                        for param in &method.params {
                            let param_decl = self.add_declaration(
                                &param.name,
                                BindingKind::InterfaceParameter,
                                method.pos,
                                false,
                                None,
                            );
                            self.analysis.declarations[param_decl.index as usize].entry_value =
                                false;
                        }
                    }
                }
                HirTopItem::Method { method_index } => {
                    let method = self.program.methods.get(*method_index).ok_or_else(|| {
                        BindingAnalysisError::new(
                            format!("methods[{method_index}] 不存在"),
                            Default::default(),
                        )
                    })?;
                    let decl = self.add_declaration(
                        &method.function.name,
                        BindingKind::Method,
                        method.function.pos,
                        self.is_exported(&method.function.name),
                        None,
                    );
                    self.analysis.declarations[decl.index as usize].binding = None;
                    let _ = decl;
                    self.analyze_function(
                        &method.function,
                        &root,
                        Some((method.class_name.as_str(), method.receiver_name.as_str())),
                    )?;
                }
                HirTopItem::ExtensionMethod {
                    extension_method_index,
                } => {
                    let method = self
                        .program
                        .extension_methods
                        .get(*extension_method_index)
                        .ok_or_else(|| {
                            BindingAnalysisError::new(
                                format!("extension_methods[{extension_method_index}] 不存在"),
                                Default::default(),
                            )
                        })?;
                    let decl = self.add_declaration(
                        &method.function.name,
                        BindingKind::ExtensionMethod,
                        method.function.pos,
                        self.is_exported(&method.function.name),
                        None,
                    );
                    self.analysis.declarations[decl.index as usize].binding = None;
                    self.analyze_function(
                        &method.function,
                        &root,
                        Some((method.target_name.as_str(), method.receiver_name.as_str())),
                    )?;
                }
                HirTopItem::NamedType { named_type_index } => {
                    let ty = self
                        .program
                        .named_types
                        .get(*named_type_index)
                        .ok_or_else(|| {
                            BindingAnalysisError::new(
                                format!("named_types[{named_type_index}] 不存在"),
                                Default::default(),
                            )
                        })?;
                    let decl = self.add_declaration(
                        &ty.name,
                        BindingKind::NamedType,
                        ty.pos,
                        self.is_exported(&ty.name),
                        None,
                    );
                    // 类型声明不占运行时根值槽；名字仅用于本模块后续构造时序。
                    let _ = decl;
                    if !root.named_types.iter().any(|n| n == &ty.name) {
                        root.named_types.push(ty.name.clone());
                    }
                }
                HirTopItem::Entry(index) => {
                    let Some(stmt) = self.program.entry.get(*index) else {
                        return Err(BindingAnalysisError::new(
                            format!("entry[{index}] 不存在"),
                            Default::default(),
                        ));
                    };
                    if seen_entries[*index] {
                        return Err(BindingAnalysisError::new(
                            format!("entry[{index}] 在 top_order 中重复"),
                            stmt_pos(stmt),
                        ));
                    }
                    seen_entries[*index] = true;
                    self.analyze_stmt(stmt, &mut root)?;
                }
            }
        }
        if let Some(index) = seen_entries.iter().position(|seen| !seen) {
            return Err(BindingAnalysisError::new(
                format!("entry[{index}] 未在 top_order 中登记"),
                self.program
                    .entry
                    .get(index)
                    .map(stmt_pos)
                    .unwrap_or_default(),
            ));
        }
        Ok(())
    }

    fn import_for_name(&self, name: &str, ctx: &Context) -> Option<(BindingId, Option<String>)> {
        let (id, _) = ctx.lookup(name)?;
        let binding = self.analysis.binding(id)?;
        (binding.kind == BindingKind::Import).then(|| (id, binding.import_path.clone()))
    }

    fn record_member(&mut self, object: &HirExpr, name: &str, pos: Position, ctx: &Context) {
        let import = match object {
            HirExpr::Ident { name, .. } => self.import_for_name(name, ctx),
            _ => None,
        };
        let resolution = match import {
            Some((import, path)) => Resolution::ImportedMember {
                import: Some(import),
                module_name: match object {
                    HirExpr::Ident { name, .. } => name.clone(),
                    _ => unreachable!(),
                },
                path,
                member: name.to_string(),
            },
            None => Resolution::DynamicMember {
                member: name.to_string(),
            },
        };
        self.record_reference(name, pos, resolution);
    }

    fn record_through(&mut self, name: &str, pos: Position, ctx: &Context) {
        let module_name = self
            .through_modules
            .last()
            .cloned()
            .expect("Through 上下文中存在模块名");
        let import = self.import_for_name(&module_name, ctx);
        self.record_reference(
            name,
            pos,
            Resolution::ImportedMember {
                import: import.as_ref().map(|(id, _)| *id),
                module_name,
                path: import.and_then(|(_, path)| path),
                member: name.to_string(),
            },
        );
    }

    fn resolve_name(&mut self, name: &str, pos: Position, access: Access, ctx: &Context) {
        let resolution = match ctx.lookup(name) {
            Some((binding, captured)) => Resolution::Resolved {
                binding,
                access,
                captured,
            },
            None => Resolution::RuntimeFallback { access },
        };
        self.record_reference(name, pos, resolution);
    }

    fn declare_local(
        &mut self,
        name: &str,
        kind: BindingKind,
        pos: Position,
        ctx: &mut Context,
        reuse: bool,
    ) -> DeclarationId {
        let decl = self.add_declaration(name, kind, pos, false, None);
        let binding = if reuse {
            ctx.declare_reusing_own(name, |scope, root| self.attach_binding(decl, scope, root))
        } else {
            ctx.declare_new(name, |scope, root| self.attach_binding(decl, scope, root))
        };
        self.bind_declaration(decl, binding);
        self.note_declaration_scope(decl, ctx.scopes.last().expect("当前作用域").id);
        decl
    }

    fn with_block(&mut self, ctx: &mut Context, body: &[HirStmt]) -> AnalysisResult<()> {
        let parent = ctx.scopes.last().expect("至少一个作用域").id;
        let depth = ctx.scopes.last().expect("至少一个作用域").function_depth;
        let id = self.next_scope();
        self.analysis.scopes.push(ScopeRecord {
            id,
            parent: Some(parent),
            function_depth: depth,
            entries: Vec::new(),
        });
        ctx.push_block(|_, _| id);
        for stmt in body {
            self.analyze_stmt(stmt, ctx)?;
        }
        ctx.pop_block();
        Ok(())
    }

    fn analyze_stmt(&mut self, stmt: &HirStmt, ctx: &mut Context) -> AnalysisResult<()> {
        match stmt {
            HirStmt::Return(values, _) => {
                for value in values {
                    self.analyze_expr(value, ctx)?;
                }
            }
            HirStmt::Expr(expr) => self.analyze_expr(expr, ctx)?,
            HirStmt::Spawn { call, .. } => self.analyze_spawn(call, ctx)?,
            HirStmt::Defer { call, .. } => self.analyze_defer(call, ctx)?,
            HirStmt::Let { name, value, pos } => {
                self.analyze_expr(value, ctx)?;
                self.declare_local(name, BindingKind::Local, *pos, ctx, true);
            }
            HirStmt::NoInitDecl { name, pos } => {
                self.declare_local(name, BindingKind::Local, *pos, ctx, true);
            }
            HirStmt::Assign { name, value, pos } => {
                self.analyze_expr(value, ctx)?;
                self.resolve_name(name, *pos, Access::Write, ctx);
            }
            HirStmt::ImplicitAssign { name, value, pos } => {
                self.analyze_expr(value, ctx)?;
                if ctx.lookup(name).is_some() {
                    self.resolve_name(name, *pos, Access::Write, ctx);
                } else {
                    self.declare_local(name, BindingKind::Local, *pos, ctx, true);
                    self.resolve_name(name, *pos, Access::Write, ctx);
                }
            }
            HirStmt::CompoundAssign {
                target, value, pos, ..
            } => {
                if let HirExpr::Ident { name, .. } = target.as_ref() {
                    self.resolve_name(name, *pos, Access::ReadWrite, ctx);
                } else {
                    self.analyze_expr(target, ctx)?;
                }
                self.analyze_expr(value, ctx)?;
            }
            HirStmt::Block(body) => self.with_block(ctx, body)?,
            HirStmt::If {
                branches, else_, ..
            } => {
                for branch in branches {
                    self.analyze_expr(&branch.condition, ctx)?;
                    self.with_block(ctx, &branch.body)?;
                }
                if let Some(body) = else_ {
                    self.with_block(ctx, body)?;
                }
            }
            HirStmt::While {
                condition, body, ..
            } => {
                self.analyze_expr(condition, ctx)?;
                self.with_block(ctx, body)?;
            }
            HirStmt::Repeat { body, until, .. } => {
                self.with_block(ctx, body)?;
                self.analyze_expr(until, ctx)?;
            }
            HirStmt::Break(_) | HirStmt::Continue(_) => {}
            HirStmt::Times { count, body, .. } => {
                self.analyze_expr(count, ctx)?;
                self.with_block(ctx, body)?;
            }
            HirStmt::ForEach {
                iterable,
                element,
                index,
                body,
                pos,
            } => {
                self.analyze_expr(iterable, ctx)?;
                // 后端先在当前作用域分配迭代名，再把同一名字加入循环体作用域；
                // 因此循环结束后该名字仍可见，不能按纯块级声明处理。
                self.declare_local(element, BindingKind::ForElement, *pos, ctx, false);
                if let Some(index) = index {
                    self.declare_local(index, BindingKind::ForIndex, *pos, ctx, false);
                }
                let parent = ctx.scopes.last().expect("至少一个作用域").id;
                let depth = ctx.scopes.last().expect("至少一个作用域").function_depth;
                let id = self.next_scope();
                self.analysis.scopes.push(ScopeRecord {
                    id,
                    parent: Some(parent),
                    function_depth: depth,
                    entries: Vec::new(),
                });
                ctx.push_block(|_, _| id);
                for stmt in body {
                    self.analyze_stmt(stmt, ctx)?;
                }
                ctx.pop_block();
            }
            HirStmt::Switch {
                subject, branches, ..
            } => {
                let parent = ctx.scopes.last().expect("至少一个作用域").id;
                let depth = ctx.scopes.last().expect("至少一个作用域").function_depth;
                let id = self.next_scope();
                self.analysis.scopes.push(ScopeRecord {
                    id,
                    parent: Some(parent),
                    function_depth: depth,
                    entries: Vec::new(),
                });
                ctx.push_block(|_, _| id);
                if let Some(subject) = subject {
                    self.analyze_expr(subject, ctx)?;
                }
                for branch in branches {
                    match &branch.kind {
                        HirSwitchKind::Guard(expr) => self.analyze_expr(expr, ctx)?,
                        HirSwitchKind::Match(values) => {
                            for value in values {
                                self.analyze_expr(value, ctx)?;
                            }
                        }
                        HirSwitchKind::Default => {}
                    }
                    self.with_block(ctx, &branch.body)?;
                }
                ctx.pop_block();
            }
            HirStmt::FieldAssign { object, value, .. } => {
                self.analyze_expr(object, ctx)?;
                self.analyze_expr(value, ctx)?;
            }
            HirStmt::IndexAssign {
                target,
                index,
                value,
                ..
            } => {
                self.analyze_expr(target, ctx)?;
                self.analyze_expr(index, ctx)?;
                self.analyze_expr(value, ctx)?;
            }
            HirStmt::MultiDecl {
                names, value, pos, ..
            } => {
                self.analyze_expr(value, ctx)?;
                for name in names {
                    self.declare_local(name, BindingKind::Local, *pos, ctx, false);
                }
            }
            HirStmt::MultiAssign {
                names, value, pos, ..
            } => {
                self.analyze_expr(value, ctx)?;
                for name in names {
                    self.resolve_name(name, *pos, Access::Write, ctx);
                }
            }
            HirStmt::Import { path, name, pos } => {
                let decl = self.declare_local(name, BindingKind::Import, *pos, ctx, false);
                let binding = self.analysis.declarations[decl.index as usize]
                    .binding
                    .expect("导入声明应产生绑定");
                self.analysis.bindings[binding.index as usize].import_path = Some(path.clone());
            }
        }
        Ok(())
    }

    fn analyze_call(
        &mut self,
        name: &str,
        pos: Position,
        args: &[HirExpr],
        mixfix: bool,
        ctx: &mut Context,
    ) -> AnalysisResult<()> {
        for arg in args {
            self.analyze_expr(arg, ctx)?;
        }
        if mixfix {
            self.record_reference(
                name,
                pos,
                Resolution::DynamicMember {
                    member: name.to_string(),
                },
            );
            return Ok(());
        }
        if let Some((binding, spec)) = self
            .native_aliases
            .iter()
            .rev()
            .find(|(n, _, _)| n == name)
            .map(|(_, id, spec)| (*id, spec.clone()))
        {
            self.record_reference(name, pos, Resolution::NativeAlias { binding, spec });
            return Ok(());
        }
        let bound = ctx.lookup(name).is_some();
        let special = match name {
            "恢复" if !bound => Some(SpecialCallKind::Recover),
            "崩溃了" if !bound => Some(SpecialCallKind::Throw),
            _ if !bound
                && !self.native_aliases.iter().any(|(n, _, _)| n == name)
                && ctx.named_types.iter().any(|n| n == name) =>
            {
                Some(SpecialCallKind::NamedTypeConstruction)
            }
            _ => None,
        };
        if let Some(kind) = special {
            self.record_reference(
                name,
                pos,
                Resolution::SpecialCall {
                    name: name.to_string(),
                    kind,
                },
            );
            return Ok(());
        }
        if !self.through_modules.is_empty() {
            self.record_through(name, pos, ctx);
            return Ok(());
        }
        self.resolve_name(name, pos, Access::Call, ctx);
        Ok(())
    }

    fn analyze_spawn(&mut self, call: &HirExpr, ctx: &mut Context) -> AnalysisResult<()> {
        match call {
            HirExpr::Call {
                name, args, pos, ..
            } => {
                for arg in args {
                    self.analyze_expr(arg, ctx)?;
                }
                if self.through_modules.is_empty() {
                    self.resolve_name(name, *pos, Access::Call, ctx);
                } else {
                    self.record_through(name, *pos, ctx);
                }
            }
            HirExpr::MethodCall {
                receiver,
                name,
                args,
                pos,
            } => {
                for arg in args {
                    self.analyze_expr(arg, ctx)?;
                }
                self.analyze_expr(receiver, ctx)?;
                self.record_member(receiver, name, *pos, ctx);
            }
            _ => {}
        }
        Ok(())
    }

    fn analyze_defer(&mut self, call: &HirExpr, outer: &mut Context) -> AnalysisResult<()> {
        match call {
            HirExpr::Call {
                name, args, pos, ..
            } => {
                for arg in args {
                    self.analyze_expr(arg, outer)?;
                }
                let child = self.child_context(outer);
                if let Some((binding, spec)) = self
                    .native_aliases
                    .iter()
                    .find(|(n, _, _)| n == name)
                    .map(|(_, id, spec)| (*id, spec.clone()))
                {
                    self.record_reference(name, *pos, Resolution::NativeAlias { binding, spec });
                } else if !self.through_modules.is_empty() {
                    self.record_through(name, *pos, &child);
                } else {
                    self.resolve_name(name, *pos, Access::Call, &child);
                }
            }
            HirExpr::MethodCall {
                receiver,
                name,
                args,
                pos,
            } => {
                for arg in args {
                    self.analyze_expr(arg, outer)?;
                }
                let mut child = self.child_context(outer);
                self.analyze_expr(receiver, &mut child)?;
                self.record_member(receiver, name, *pos, &child);
            }
            HirExpr::IndirectCall { callee, args, .. } => {
                for arg in args {
                    self.analyze_expr(arg, outer)?;
                }
                let mut child = self.child_context(outer);
                self.analyze_expr(callee, &mut child)?;
            }
            HirExpr::Function { .. } => {
                let mut child = self.child_context(outer);
                self.analyze_expr(call, &mut child)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn analyze_expr(&mut self, expr: &HirExpr, ctx: &mut Context) -> AnalysisResult<()> {
        match expr {
            HirExpr::Int(..)
            | HirExpr::Str(..)
            | HirExpr::Bool(..)
            | HirExpr::Nil(_)
            | HirExpr::Float(..)
            | HirExpr::Char(..) => {}
            HirExpr::Ident { name, pos } => {
                if self.through_modules.is_empty() {
                    self.resolve_name(name, *pos, Access::Read, ctx);
                } else {
                    self.record_through(name, *pos, ctx);
                }
            }
            HirExpr::Call {
                name,
                args,
                mixfix,
                pos,
            } => self.analyze_call(name, *pos, args, mixfix.is_some(), ctx)?,
            HirExpr::IndirectCall { callee, args, .. } => {
                self.analyze_expr(callee, ctx)?;
                for arg in args {
                    self.analyze_expr(arg, ctx)?;
                }
            }
            HirExpr::Function { function, pos, .. } => {
                self.analyze_function(function, ctx, None)?;
                if !function.name.is_empty() {
                    // 具名函数表达式的函数体不会提前看到该名字；编译完闭包后
                    // 才在外层声明/复用同名绑定，与后端自绑定顺序一致。
                    self.declare_local(&function.name, BindingKind::Local, *pos, ctx, true);
                    self.analyze_tags(&function.tags, ctx)?;
                }
            }
            HirExpr::Spawn { call, .. } => self.analyze_spawn(call, ctx)?,
            HirExpr::Binary { left, right, .. } => {
                self.analyze_expr(left, ctx)?;
                self.analyze_expr(right, ctx)?;
            }
            HirExpr::InterpStr { exprs, .. } => {
                for expr in exprs {
                    self.analyze_expr(expr, ctx)?;
                }
            }
            HirExpr::Unary { operand, .. } => self.analyze_expr(operand, ctx)?,
            HirExpr::Update { target, pos, .. } => {
                if let HirExpr::Ident { name, .. } = target.as_ref() {
                    self.resolve_name(name, *pos, Access::ReadWrite, ctx);
                } else {
                    self.analyze_expr(target, ctx)?;
                }
            }
            HirExpr::Member { object, name, pos } => {
                self.analyze_expr(object, ctx)?;
                self.record_member(object, name, *pos, ctx);
            }
            HirExpr::Index { target, index, .. } => {
                self.analyze_expr(target, ctx)?;
                self.analyze_expr(index, ctx)?;
            }
            HirExpr::MethodCall {
                receiver,
                name,
                args,
                pos,
            }
            | HirExpr::ImplicitReceiverCall {
                receiver,
                name,
                args,
                pos,
                ..
            } => {
                for arg in args {
                    self.analyze_expr(arg, ctx)?;
                }
                self.analyze_expr(receiver, ctx)?;
                self.record_member(receiver, name, *pos, ctx);
            }
            HirExpr::MemberMixfixCall {
                receiver,
                name,
                args,
                pos,
                ..
            } => {
                for arg in args {
                    self.analyze_expr(arg, ctx)?;
                }
                self.analyze_expr(receiver, ctx)?;
                self.record_member(receiver, name, *pos, ctx);
            }
            HirExpr::MaybeCall { callee, .. } => self.analyze_expr(callee, ctx)?,
            HirExpr::Array { elements, .. } | HirExpr::Tuple { elements, .. } => {
                for element in elements {
                    self.analyze_expr(element, ctx)?;
                }
            }
            HirExpr::Dict { pairs, .. } => {
                for pair in pairs {
                    if let Some(key) = &pair.key {
                        self.analyze_expr(key, ctx)?;
                    }
                    self.analyze_expr(&pair.value, ctx)?;
                }
            }
            HirExpr::Slice {
                target, low, high, ..
            } => {
                self.analyze_expr(target, ctx)?;
                if let Some(low) = low {
                    self.analyze_expr(low, ctx)?;
                }
                if let Some(high) = high {
                    self.analyze_expr(high, ctx)?;
                }
            }
            HirExpr::Composite { model, fields, .. } => {
                self.analyze_expr(model, ctx)?;
                for field in fields {
                    if let Some(value) = &field.value {
                        self.analyze_expr(value, ctx)?;
                    }
                }
            }
            HirExpr::Spread { value, .. } => self.analyze_expr(value, ctx)?,
            HirExpr::TypeTest { object, .. } | HirExpr::TypeCast { object, .. } => {
                self.analyze_expr(object, ctx)?;
            }
            HirExpr::Through {
                module_name,
                expr,
                pos,
                ..
            } => {
                self.resolve_name(module_name, *pos, Access::Read, ctx);
                self.through_modules.push(module_name.clone());
                let result = self.analyze_expr(expr, ctx);
                self.through_modules.pop();
                result?;
            }
        }
        Ok(())
    }

    fn analyze_class(&mut self, class: &crate::HirClass, root: &mut Context) -> AnalysisResult<()> {
        let decl = self.add_declaration(
            &class.name,
            BindingKind::Class,
            class.pos,
            self.is_exported(&class.name),
            class.native.as_ref().map(|n| n.spec.clone()),
        );
        let binding = root.declare_reusing_own(&class.name, |scope, is_root| {
            self.attach_binding(decl, scope, is_root)
        });
        self.bind_declaration(decl, binding);
        self.note_declaration_scope(decl, root.scopes.last().expect("根作用域").id);
        self.analyze_tags(&class.tags, root)?;
        Ok(())
    }

    fn analyze_tags(&mut self, tags: &[crate::HirTag], ctx: &Context) -> AnalysisResult<()> {
        for tag in tags {
            for arg in &tag.positional {
                let mut ctx = ctx.clone();
                self.analyze_expr(arg, &mut ctx)?;
            }
            for arg in &tag.named {
                let mut ctx = ctx.clone();
                self.analyze_expr(&arg.value, &mut ctx)?;
            }
        }
        Ok(())
    }

    fn analyze_param_default(
        &mut self,
        param: &crate::HirParam,
        outer: &Context,
    ) -> AnalysisResult<()> {
        if let Some(default) = &param.default {
            let mut ctx = outer.clone();
            self.analyze_expr(default, &mut ctx)?;
        }
        Ok(())
    }

    fn child_context(&mut self, outer: &Context) -> Context {
        let parent = outer.scopes.last().expect("外层至少一个作用域").clone();
        let depth = parent.function_depth + 1;
        let scope_id = self.next_scope();
        self.analysis.scopes.push(ScopeRecord {
            id: scope_id,
            parent: Some(parent.id),
            function_depth: depth,
            entries: Vec::new(),
        });
        let mut scopes = outer.scopes.clone();
        scopes.push(Scope {
            id: scope_id,
            function_depth: depth,
            entries: Vec::new(),
        });
        Context {
            scopes,
            own_start: outer.scopes.len(),
            named_types: outer.named_types.clone(),
        }
    }

    fn analyze_function(
        &mut self,
        function: &crate::HirFunction,
        outer: &Context,
        method: Option<(&str, &str)>,
    ) -> AnalysisResult<()> {
        let mut ctx = self.child_context(outer);
        let scope_id = ctx.scopes.last().expect("函数作用域").id;

        let explicit_self = method
            .and_then(|(_, receiver_name)| function.params.first().map(|p| p.name == receiver_name))
            .unwrap_or(false);
        if let Some((_, receiver_name)) = method {
            let decl = self.add_declaration(
                receiver_name,
                BindingKind::Receiver,
                function.pos,
                false,
                None,
            );
            let binding = ctx.declare_new(receiver_name, |scope, root| {
                self.attach_binding(decl, scope, root)
            });
            self.bind_declaration(decl, binding);
            self.note_declaration_scope(decl, scope_id);
        }

        let body_params = if explicit_self {
            &function.params[1..]
        } else {
            &function.params[..]
        };
        for param in body_params {
            let decl = self.add_declaration(
                &param.name,
                BindingKind::Parameter,
                function.pos,
                false,
                None,
            );
            let binding = ctx.declare_new(&param.name, |scope, root| {
                self.attach_binding(decl, scope, root)
            });
            self.bind_declaration(decl, binding);
            self.note_declaration_scope(decl, scope_id);
        }
        for param in body_params {
            self.analyze_param_default(param, &ctx)?;
        }
        for stmt in &function.body {
            self.analyze_stmt(stmt, &mut ctx)?;
        }
        Ok(())
    }
}

fn stmt_pos(stmt: &HirStmt) -> Position {
    match stmt {
        HirStmt::Return(_, pos)
        | HirStmt::Spawn { pos, .. }
        | HirStmt::Defer { pos, .. }
        | HirStmt::Break(pos)
        | HirStmt::Continue(pos)
        | HirStmt::NoInitDecl { pos, .. }
        | HirStmt::Assign { pos, .. }
        | HirStmt::CompoundAssign { pos, .. }
        | HirStmt::If { pos, .. }
        | HirStmt::While { pos, .. }
        | HirStmt::Times { pos, .. }
        | HirStmt::ForEach { pos, .. }
        | HirStmt::Switch { pos, .. }
        | HirStmt::FieldAssign { pos, .. }
        | HirStmt::IndexAssign { pos, .. }
        | HirStmt::MultiDecl { pos, .. }
        | HirStmt::MultiAssign { pos, .. }
        | HirStmt::Import { pos, .. }
        | HirStmt::ImplicitAssign { pos, .. } => *pos,
        HirStmt::Let { pos, .. } => *pos,
        HirStmt::Repeat { .. } | HirStmt::Block(_) => Position::new(0, 0),
        HirStmt::Expr(expr) => expr.pos(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fan_parser::parse_program;

    fn analyze(source: &str) -> BindingAnalysis {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = crate::lower_program(&program).expect("HIR 应降级成功");
        analyze_bindings(&hir, AnalysisModuleId(7)).expect("分析应成功")
    }

    fn resolutions<'a>(
        analysis: &'a BindingAnalysis,
        name: &'a str,
    ) -> impl Iterator<Item = &'a Resolution> {
        analysis
            .references
            .iter()
            .filter(move |r| r.name == name)
            .map(|r| &r.resolution)
    }

    #[test]
    fn 同名声明保留独立身份但按既有规则复用绑定() {
        let analysis =
            analyze("定义 函数 f()\n变量 x = 1\n如果 真 那么\n变量 x = 2\n结束\n返回 x\n结束\n");
        let declarations: Vec<_> = analysis
            .declarations
            .iter()
            .filter(|d| d.name == "x")
            .collect();
        assert_eq!(declarations.len(), 2);
        assert_ne!(declarations[0].id, declarations[1].id);
        assert_eq!(declarations[0].binding, declarations[1].binding);
        assert!(declarations[0].binding.is_some());
        assert_eq!(
            analysis.bindings.iter().filter(|b| b.name == "x").count(),
            1
        );
        assert!(matches!(
            resolutions(&analysis, "x").last().unwrap(),
            Resolution::Resolved {
                captured: false,
                ..
            }
        ));
    }

    #[test]
    fn 顶层变量可见性按函数实际编译点推进() {
        let analysis = analyze(
            "定义 函数 前读()\n返回 基数\n结束\n变量 基数 = 7\n定义 函数 后读()\n返回 基数\n结束\n",
        );
        let values: Vec<_> = resolutions(&analysis, "基数").collect();
        assert_eq!(values.len(), 2);
        assert!(matches!(
            values[0],
            Resolution::RuntimeFallback {
                access: Access::Read
            }
        ));
        assert!(matches!(
            values[1],
            Resolution::Resolved { captured: true, .. }
        ));
        let Resolution::Resolved { binding, .. } = values[1] else {
            panic!("后读应链接根绑定");
        };
        assert!(analysis.binding(*binding).unwrap().root);
    }

    #[test]
    fn 重复分析结果完全一致() {
        let source = "导入 \"工具\" 作为 工具\n定义 函数 f(整数 x)\n返回 工具.值 加 x\n结束\n";
        let first = analyze(source);
        let second = analyze(source);
        assert_eq!(first, second);
        assert!(first.references.iter().any(|r| matches!(
            &r.resolution,
            Resolution::ImportedMember { member, .. } if member == "值"
        )));
    }

    #[test]
    fn native优先与through成员不会被同名局部截获() {
        let analysis = analyze(
            "定义 原生(\"print\") 函数 打印(任意... 值)\n返回 空\n结束\n\
             导入 \"工具\" 作为 工具\n\
             定义 函数 f(整数 打印)\n\
             打印(打印)\n\
             通过 工具 加倍(3)\n\
             返回 通过 工具 值\n\
             结束\n",
        );
        assert!(analysis.references.iter().any(|r| matches!(
            &r.resolution,
            Resolution::NativeAlias { spec, .. } if spec == "print"
        )));
        let through: Vec<_> = analysis
            .references
            .iter()
            .filter(|r| matches!(r.resolution, Resolution::ImportedMember { .. }))
            .collect();
        assert!(through.len() >= 2, "{through:#?}");
        assert!(through.iter().all(|r| matches!(
            &r.resolution,
            Resolution::ImportedMember { module_name, .. } if module_name == "工具"
        )));
        // 原生调用的实参仍是普通参数读取。
        assert!(!resolutions(&analysis, "打印").any(|r| matches!(
            r,
            Resolution::Resolved {
                access: Access::Call,
                ..
            }
        )));
    }

    #[test]
    fn native模型有入口值且重复native别名取最后声明() {
        let analysis = analyze(
            "定义 原生(\"codec.user\") 模型 用户\n结束\n\
             定义 原生(\"print\") 函数 打印(任意 x)\n返回 空\n结束\n\
             定义 原生(\"sqrt\") 函数 打印(任意 x, 任意 y)\n返回 空\n结束\n\
             定义 函数 f()\n打印(1, 2)\n结束\n",
        );
        let model = analysis
            .declarations
            .iter()
            .find(|d| d.name == "用户" && d.kind == BindingKind::Class)
            .unwrap();
        assert!(model.native_spec.is_some());
        assert!(model.entry_value, "native 模型仍有 BindClass/StoreLocal");

        let functions: Vec<_> = analysis
            .declarations
            .iter()
            .filter(|d| d.name == "打印" && d.kind == BindingKind::RootFunction)
            .collect();
        assert_eq!(functions.len(), 2);
        assert!(functions.iter().all(|d| !d.entry_value));
        let last_binding = functions[1].binding.unwrap();
        let alias = analysis
            .references
            .iter()
            .find_map(|r| match &r.resolution {
                Resolution::NativeAlias { binding, spec } if r.name == "打印" => {
                    Some((*binding, spec.as_str()))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(alias, (last_binding, "sqrt"));
    }

    #[test]
    fn 多层捕获指向外层绑定且不含槽位() {
        let analysis = analyze(
            "定义 函数 外层()\n变量 基数 = 100\n\
             变量 f = (整数 x) => (整数 y) => x 加 基数 加 y\n\
             返回 f\n结束\n",
        );
        let captured: Vec<_> = analysis
            .references
            .iter()
            .filter(|r| matches!(r.resolution, Resolution::Resolved { captured: true, .. }))
            .collect();
        assert!(captured.len() >= 2, "{captured:#?}");
        assert!(analysis.bindings.iter().all(|b| !b.name.is_empty()));
    }

    #[test]
    fn 无入口槽的类型和方法导出不伪造根绑定() {
        let analysis = analyze(
            "公开 定义 类型 状态 为 整数\n\
             公开 定义 模型 盒\n公开 属性 整数 值\n结束\n\
             公开 定义 盒 的 方法 取() -> 整数\n返回 自己.值\n结束\n",
        );
        let ty = analysis
            .declarations
            .iter()
            .find(|d| d.name == "状态" && d.kind == BindingKind::NamedType)
            .unwrap();
        assert!(ty.exported);
        assert_eq!(ty.binding, None);
        let method = analysis
            .declarations
            .iter()
            .find(|d| d.kind == BindingKind::Method)
            .unwrap();
        assert_eq!(method.binding, None);
    }

    #[test]
    fn 损坏顶层索引明确报错() {
        let (program, errors) = parse_program("变量 x = 1\n");
        assert!(errors.is_empty(), "{errors:?}");
        let mut hir = crate::lower_program(&program).unwrap();
        hir.top_order.clear();
        let error = analyze_bindings(&hir, AnalysisModuleId(0)).expect_err("缺 Entry 应报错");
        assert!(error.message.contains("未在 top_order 中登记"));

        hir.top_order.push(HirTopItem::Entry(0));
        let ok = analyze_bindings(&hir, AnalysisModuleId(0)).unwrap();
        assert!(ok.references.is_empty());
    }

    #[test]
    fn 未知全局不是分析错误且读写分类不同() {
        let analysis = analyze("x = 1\ny = 未知 加 2\n");
        assert!(resolutions(&analysis, "未知").any(|r| matches!(
            r,
            Resolution::RuntimeFallback {
                access: Access::Read
            }
        )));
        assert!(resolutions(&analysis, "x").any(|r| matches!(
            r,
            Resolution::Resolved {
                access: Access::Write,
                ..
            }
        )));
        assert!(resolutions(&analysis, "y").any(|r| matches!(
            r,
            Resolution::Resolved {
                access: Access::Write,
                ..
            }
        )));
    }

    #[test]
    fn 前向函数预声明且每个引用有唯一id() {
        let analysis = analyze("定义 函数 甲()\n返回 乙()\n结束\n定义 函数 乙()\n返回 1\n结束\n");
        assert!(resolutions(&analysis, "乙").any(|r| matches!(
            r,
            Resolution::Resolved {
                access: Access::Call,
                ..
            }
        )));
        let mut ids: Vec<_> = analysis.references.iter().map(|r| r.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), analysis.references.len());
        assert!(analysis
            .declarations
            .iter()
            .filter(|d| d.kind == BindingKind::RootFunction)
            .all(|d| d.entry_value));
    }

    #[test]
    fn 特殊调用只在未绑定时成立且命名类型按时点可见() {
        let analysis = analyze(
            "定义 函数 甲()\n恢复()\n崩溃了(\"x\")\n结束\n\
             定义 类型 状态 为 整数\n\
             定义 函数 乙()\n返回 状态(1)\n结束\n\
             定义 函数 丙(任意 崩溃了)\n崩溃了(1)\n结束\n",
        );
        assert!(analysis.references.iter().any(|r| matches!(
            &r.resolution,
            Resolution::SpecialCall {
                kind: SpecialCallKind::Recover,
                ..
            }
        )));
        assert!(analysis.references.iter().any(|r| matches!(
            &r.resolution,
            Resolution::SpecialCall {
                kind: SpecialCallKind::Throw,
                ..
            }
        )));
        assert!(analysis.references.iter().any(|r| matches!(
            &r.resolution,
            Resolution::SpecialCall {
                kind: SpecialCallKind::NamedTypeConstruction,
                ..
            }
        )));
        assert_eq!(
            analysis
                .references
                .iter()
                .filter(|r| matches!(
                    r.resolution,
                    Resolution::SpecialCall {
                        kind: SpecialCallKind::Throw,
                        ..
                    }
                ))
                .count(),
            1,
            "丙中的同名参数应覆盖特殊调用：{analysis:#?}"
        );
    }

    #[test]
    fn 导入路径和接收者签名被保留() {
        let analysis = analyze(
            "导入 \"库/工具\" 作为 工具\n\
             公开 定义 模型 盒\n结束\n\
             定义 盒 的 方法 取(任意 自己, 整数 数量)\n返回 自己.值 加 数量 加 工具.值\n结束\n\
             定义 接口 可读\n方法 读(整数 数量)\n结束\n",
        );
        let import = analysis
            .declarations
            .iter()
            .find(|d| d.kind == BindingKind::Import)
            .unwrap();
        let path = analysis
            .binding(import.binding.unwrap())
            .unwrap()
            .import_path
            .as_deref();
        assert_eq!(path, Some("库/工具"));
        assert!(analysis.references.iter().any(|r| matches!(
            &r.resolution,
            Resolution::ImportedMember {
                import: Some(id),
                path: Some(path),
                ..
            } if *id == import.binding.unwrap() && path == "库/工具"
        )));
        let receiver = analysis
            .declarations
            .iter()
            .find(|d| d.kind == BindingKind::Receiver)
            .unwrap();
        assert_eq!(receiver.name, "自己");
        assert!(analysis.references.iter().any(|r| matches!(
            r.resolution,
            Resolution::Resolved { binding, .. } if Some(binding) == receiver.binding
        )));
        assert!(analysis
            .declarations
            .iter()
            .any(|d| d.kind == BindingKind::InterfaceMethod));
        assert!(analysis
            .declarations
            .iter()
            .any(|d| d.kind == BindingKind::InterfaceParameter && d.binding.is_none()));
        let interface = analysis
            .declarations
            .iter()
            .find(|d| d.kind == BindingKind::Interface)
            .unwrap();
        assert!(interface.entry_value);
    }

    #[test]
    fn 循环迭代名在块外仍指向同一绑定() {
        let analysis = analyze("定义 函数 f()\n遍历 [1] 中的 x\n返回 x\n结束\n返回 x\n结束\n");
        let x_bindings: Vec<_> = analysis
            .references
            .iter()
            .filter(|r| r.name == "x")
            .filter_map(|r| match r.resolution {
                Resolution::Resolved { binding, .. } => Some(binding),
                _ => None,
            })
            .collect();
        assert_eq!(x_bindings.len(), 2);
        assert_eq!(x_bindings[0], x_bindings[1]);
        assert_eq!(
            analysis
                .declarations
                .iter()
                .filter(|d| d.name == "x" && d.binding.is_some())
                .count(),
            1
        );
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn 同位置引用由唯一id区分且类型和字段不成声明() {
        let pos = Position::new(9, 9);
        let mut program = HirProgram::default();
        program.entry = vec![
            HirStmt::Assign {
                name: "甲".to_string(),
                value: HirExpr::Ident {
                    name: "乙".to_string(),
                    pos,
                },
                pos,
            },
            HirStmt::Assign {
                name: "丙".to_string(),
                value: HirExpr::Ident {
                    name: "丁".to_string(),
                    pos,
                },
                pos,
            },
        ];
        program.top_order = vec![HirTopItem::Entry(0), HirTopItem::Entry(1)];
        let analysis = analyze_bindings(&program, AnalysisModuleId(0)).unwrap();
        assert_eq!(analysis.references.len(), 4);
        assert!(analysis.references.iter().all(|r| r.pos == pos));
        let ids: std::collections::BTreeSet<_> = analysis.references.iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), 4);

        let typed =
            analyze("模型 盒\n公开 属性 整数 值\n结束\n函数 f(整数 数量)\n返回 自己.值\n结束\n");
        assert!(!typed.declarations.iter().any(|d| d.name == "整数"));
        assert!(!typed.declarations.iter().any(|d| d.name == "值"));
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn mixfix保留动态成员而不建立静态函数边() {
        let mixfix = crate::HirMixfix {
            root: "计算".to_string(),
            segments: vec!["计算".to_string(), "为".to_string()],
            connectors: vec![String::new(), "为".to_string()],
            group_sizes: vec![1, 1],
        };
        let mut program = HirProgram::default();
        program.entry = vec![HirStmt::Expr(HirExpr::Call {
            name: "计算".to_string(),
            args: vec![HirExpr::Int(1, Position::new(1, 1))],
            mixfix: Some(Box::new(mixfix)),
            pos: Position::new(1, 1),
        })];
        program.top_order = vec![HirTopItem::Entry(0)];
        let analysis = analyze_bindings(&program, AnalysisModuleId(0)).unwrap();
        assert!(analysis.references.iter().any(|r| matches!(
            &r.resolution,
            Resolution::DynamicMember { member } if member == "计算"
        )));
        assert!(!analysis.declarations.iter().any(|d| d.name == "计算"));
    }

    #[test]
    fn 损坏函数索引在分析前明确失败() {
        let (program, errors) = parse_program("定义 函数 f()\n返回 1\n结束\n");
        assert!(errors.is_empty(), "{errors:?}");
        let mut hir = crate::lower_program(&program).unwrap();
        let HirTopItem::Function { func_index, .. } = &mut hir.top_order[0] else {
            panic!("应为函数顶层项");
        };
        *func_index = 99;
        let error = analyze_bindings(&hir, AnalysisModuleId(0)).expect_err("越界应报错");
        assert!(error.message.contains("functions[99] 不存在"));
    }
}
