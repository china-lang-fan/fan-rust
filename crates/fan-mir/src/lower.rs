//! 普通顶层函数直线体的 HIR→MIR 降级。
//!
//! 这是窄口子集：不处理控制流、调用、容器、闭包、Defer、Spawn 或类型检查。
//! 未支持构造显式报错，绝不以 Nil、跳过语句或猜测名字身份的方式生成 MIR。

use std::fmt;

use fan_ast::Position;
use fan_hir::{
    Access, BindingAnalysis, BindingId, BindingKind, DeclarationId, HirExpr, HirFunction,
    HirProgram, HirStmt, NameReference, Resolution,
};

use crate::model::{
    MirBlock, MirBlockId, MirConstant, MirFunction, MirFunctionId, MirInstruction,
    MirInstructionKind, MirParam, MirTerminator, MirValueId,
};

/// HIR→MIR 降级失败；不是运行时未定义名字或类型错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirLowerError {
    pub message: String,
    pub pos: Option<Position>,
    pub function: Option<String>,
    pub function_index: Option<usize>,
}

impl MirLowerError {
    fn new(pos: Position, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            pos: (pos != Position::default()).then_some(pos),
            function: None,
            function_index: None,
        }
    }

    fn in_function(mut self, function: &HirFunction, index: usize) -> Self {
        self.function = Some(if function.name.is_empty() {
            format!("functions[{index}]")
        } else {
            function.name.clone()
        });
        self.function_index = Some(index);
        self
    }
}

impl fmt::Display for MirLowerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(function) = &self.function {
            write!(f, "函数 {function}")?;
            if let Some(index) = self.function_index {
                write!(f, "（functions[{index}]）")?;
            }
            write!(f, ": ")?;
        } else if let Some(index) = self.function_index {
            write!(f, "functions[{index}]: ")?;
        }
        if let Some(pos) = self.pos {
            write!(f, "{}:{}: ", pos.line, pos.column)?;
        }
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for MirLowerError {}

pub type MirLowerResult<T> = Result<T, MirLowerError>;

/// 将一个普通顶层函数降为单基本块 MIR；`function_id.index` 可由调用方另行分配。
pub fn lower_straight_line_function(
    program: &HirProgram,
    analysis: &BindingAnalysis,
    function_index: usize,
    function_id: MirFunctionId,
) -> MirLowerResult<MirFunction> {
    if analysis.module != function_id.module {
        return Err(MirLowerError::new(
            Position::default(),
            format!(
                "分析模块 {:?} 与函数 ID 模块 {:?} 不一致",
                analysis.module, function_id.module
            ),
        ));
    }
    let function = program.functions.get(function_index).ok_or_else(|| {
        let mut error = MirLowerError::new(
            Position::default(),
            format!("HIR functions[{function_index}] 不存在"),
        );
        error.function_index = Some(function_index);
        error
    })?;

    let reject = |message: &str| {
        Err(MirLowerError::new(function.pos, message).in_function(function, function_index))
    };
    if function
        .params
        .iter()
        .any(|param| !param.type_name.is_empty())
    {
        return reject("类型化参数尚未纳入 MIR 运行时检查表示");
    }
    if function.params.iter().any(|param| param.default.is_some()) {
        return reject("默认参数尚未支持");
    }
    if function.params.iter().any(|param| param.variadic) {
        return reject("可变参数尚未支持");
    }
    if !function.return_types.is_empty() {
        return reject("返回类型标注的运行时检查尚未纳入 MIR");
    }
    if function.native.is_some() {
        return reject("native 函数尚未支持");
    }
    if function.mixfix.is_some() {
        return reject("分段函数尚未支持");
    }
    if !function.tags.is_empty() {
        return reject("带标签函数尚未支持");
    }

    let mut lower = FunctionLowering {
        analysis,
        function,
        function_index,
        function_id,
        next_value: 0,
        instructions: Vec::new(),
        return_terminator: None,
    };
    lower.run()
}

struct FunctionLowering<'a> {
    analysis: &'a BindingAnalysis,
    function: &'a HirFunction,
    function_index: usize,
    function_id: MirFunctionId,
    next_value: u32,
    instructions: Vec<MirInstruction>,
    return_terminator: Option<MirTerminator>,
}

impl FunctionLowering<'_> {
    fn error(&self, pos: Position, message: impl Into<String>) -> MirLowerError {
        MirLowerError::new(pos, message).in_function(self.function, self.function_index)
    }

    fn value_id(&mut self) -> MirValueId {
        let index = self.next_value;
        self.next_value = self.next_value.checked_add(1).expect("ValueId 序号溢出");
        MirValueId {
            module: self.function_id.module,
            function: self.function_id.index,
            index,
        }
    }

    fn emit_result(&mut self, kind: MirInstructionKind, pos: Position) -> MirValueId {
        let value = self.value_id();
        self.instructions.push(MirInstruction {
            result: Some(value),
            kind,
            pos,
        });
        value
    }

    fn emit_void(&mut self, kind: MirInstructionKind, pos: Position) {
        self.instructions.push(MirInstruction {
            result: None,
            kind,
            pos,
        });
    }

    fn run(&mut self) -> MirLowerResult<MirFunction> {
        let mut params = Vec::with_capacity(self.function.params.len());
        for param in &self.function.params {
            let declaration =
                self.find_declaration(&param.name, self.function.pos, BindingKind::Parameter)?;
            let binding =
                self.declaration_binding(declaration.id, &param.name, self.function.pos)?;
            let declaration_pos = declaration.pos;
            let value = self.value_id();
            params.push(MirParam {
                name: param.name.clone(),
                type_name: param.type_name.clone(),
                variadic: param.variadic,
                binding,
                value,
                pos: declaration_pos,
            });
        }

        for (index, stmt) in self.function.body.iter().enumerate() {
            if let HirStmt::Return(values, pos) = stmt {
                if index + 1 != self.function.body.len() {
                    return Err(self.error(*pos, "Return 只能位于当前直线函数体末尾，其后仍有语句"));
                }
                self.lower_return(values, *pos)?;
                break;
            }
            self.lower_stmt(stmt)?;
        }

        let has_return = self
            .function
            .body
            .last()
            .is_some_and(|stmt| matches!(stmt, HirStmt::Return(..)));
        if !has_return {
            let pos = self.function.pos;
            let nil = self.emit_result(MirInstructionKind::Constant(MirConstant::Nil), pos);
            self.terminate_return(vec![nil], pos);
        }

        Ok(MirFunction {
            id: self.function_id,
            name: self.function.name.clone(),
            visibility: self.function.visibility,
            params,
            return_types: self.function.return_types.clone(),
            pos: self.function.pos,
            blocks: vec![MirBlock {
                id: self.block_id(0),
                instructions: std::mem::take(&mut self.instructions),
                terminator: Some(
                    self.return_terminator
                        .take()
                        .expect("每个函数都有显式或隐式 Return"),
                ),
            }],
        })
    }

    fn block_id(&self, index: u32) -> MirBlockId {
        MirBlockId {
            module: self.function_id.module,
            function: self.function_id.index,
            index,
        }
    }

    fn terminate_return(&mut self, values: Vec<MirValueId>, pos: Position) {
        self.return_terminator = Some(MirTerminator::Return { values, pos });
    }

    fn lower_return(&mut self, values: &[HirExpr], pos: Position) -> MirLowerResult<()> {
        match values {
            [] => {
                let nil = self.emit_result(MirInstructionKind::Constant(MirConstant::Nil), pos);
                self.terminate_return(vec![nil], pos);
                Ok(())
            }
            [value] => {
                let value = self.lower_expr(value)?;
                self.terminate_return(vec![value], pos);
                Ok(())
            }
            _ => Err(self.error(pos, "多值 Return 尚未支持：多返回值约定仍待设计")),
        }
    }

    fn lower_stmt(&mut self, stmt: &HirStmt) -> MirLowerResult<()> {
        match stmt {
            HirStmt::Let { name, value, pos } => {
                let initial = self.lower_expr(value)?;
                let declaration = self.find_declaration(name, *pos, BindingKind::Local)?;
                let binding = self.declaration_binding(declaration.id, name, *pos)?;
                self.emit_void(
                    MirInstructionKind::Declare {
                        declaration: declaration.id,
                        binding,
                        value: initial,
                    },
                    *pos,
                );
                Ok(())
            }
            HirStmt::NoInitDecl { name, pos } => {
                let initial =
                    self.emit_result(MirInstructionKind::Constant(MirConstant::Nil), *pos);
                let declaration = self.find_declaration(name, *pos, BindingKind::Local)?;
                let binding = self.declaration_binding(declaration.id, name, *pos)?;
                self.emit_void(
                    MirInstructionKind::Declare {
                        declaration: declaration.id,
                        binding,
                        value: initial,
                    },
                    *pos,
                );
                Ok(())
            }
            HirStmt::Assign { name, value, pos } => {
                let initial = self.lower_expr(value)?;
                let reference = self.find_reference(name, *pos, Access::Write)?;
                self.emit_void(
                    MirInstructionKind::Store {
                        reference: reference.id,
                        value: initial,
                    },
                    *pos,
                );
                Ok(())
            }
            HirStmt::ImplicitAssign { name, value, pos } => {
                let initial = self.lower_expr(value)?;
                let reference = self.find_reference(name, *pos, Access::Write)?;
                let resolved_binding = match &reference.resolution {
                    Resolution::Resolved { binding, .. } => Some(*binding),
                    Resolution::RuntimeFallback { .. } => None,
                    _ => {
                        return Err(
                            self.error(*pos, format!("隐式赋值 {name} 的引用不是普通写解析"))
                        )
                    }
                };
                let declaration = self.optional_declaration(name, *pos, BindingKind::Local)?;
                match (resolved_binding, declaration) {
                    (Some(_), Some(declaration)) => {
                        let binding = self.declaration_binding(declaration.id, name, *pos)?;
                        self.emit_void(
                            MirInstructionKind::Declare {
                                declaration: declaration.id,
                                binding,
                                value: initial,
                            },
                            *pos,
                        );
                    }
                    (Some(_), None) | (None, None) => self.emit_void(
                        MirInstructionKind::Store {
                            reference: reference.id,
                            value: initial,
                        },
                        *pos,
                    ),
                    (None, Some(declaration)) => {
                        return Err(self.error(
                            *pos,
                            format!(
                                "隐式赋值 {name} 找到局部声明 {:?}，但引用却是 RuntimeFallback",
                                declaration.id
                            ),
                        ))
                    }
                }
                Ok(())
            }
            HirStmt::Expr(expr) => {
                let _ = self.lower_expr(expr)?;
                Ok(())
            }
            HirStmt::Return(_, pos) => Err(self.error(*pos, "Return 必须是末尾语句")),
            other => Err(self.error(
                statement_position(other),
                format!("直线 MIR 尚未支持语句：{}", stmt_kind(other)),
            )),
        }
    }

    fn lower_expr(&mut self, expr: &HirExpr) -> MirLowerResult<MirValueId> {
        let pos = expr.pos();
        match expr {
            HirExpr::Int(value, _) => {
                Ok(self.emit_result(MirInstructionKind::Constant(MirConstant::Int(*value)), pos))
            }
            HirExpr::Float(value, _) => Ok(self.emit_result(
                MirInstructionKind::Constant(MirConstant::Float(*value)),
                pos,
            )),
            HirExpr::Bool(value, _) => {
                Ok(self.emit_result(MirInstructionKind::Constant(MirConstant::Bool(*value)), pos))
            }
            HirExpr::Str(value, _) => Ok(self.emit_result(
                MirInstructionKind::Constant(MirConstant::Str(value.clone())),
                pos,
            )),
            HirExpr::Char(value, _) => {
                Ok(self.emit_result(MirInstructionKind::Constant(MirConstant::Char(*value)), pos))
            }
            HirExpr::Nil(_) => {
                Ok(self.emit_result(MirInstructionKind::Constant(MirConstant::Nil), pos))
            }
            HirExpr::Ident { name, .. } => {
                let reference = self.find_reference(name, pos, Access::Read)?;
                Ok(self.emit_result(
                    MirInstructionKind::Load {
                        reference: reference.id,
                    },
                    pos,
                ))
            }
            HirExpr::Unary { op, operand, .. } => {
                let operand = self.lower_expr(operand)?;
                Ok(self.emit_result(
                    MirInstructionKind::Unary {
                        op: op.clone(),
                        operand,
                    },
                    pos,
                ))
            }
            HirExpr::Binary {
                op, left, right, ..
            } => {
                if matches!(op.as_str(), "且" | "或" | "&&" | "||") {
                    return Err(self.error(pos, format!("短路运算 {op} 需要控制流规范化")));
                }
                let left = self.lower_expr(left)?;
                let right = self.lower_expr(right)?;
                Ok(self.emit_result(
                    MirInstructionKind::Binary {
                        op: op.clone(),
                        left,
                        right,
                    },
                    pos,
                ))
            }
            other => Err(self.error(
                pos,
                format!("直线 MIR 尚未支持表达式：{}", expr_kind(other)),
            )),
        }
    }

    fn find_declaration(
        &self,
        name: &str,
        pos: Position,
        kind: BindingKind,
    ) -> MirLowerResult<&fan_hir::Declaration> {
        self.optional_declaration(name, pos, kind)?.ok_or_else(|| {
            self.error(
                pos,
                format!("找不到 {name} 的 {kind:?} 声明（名字与位置必须唯一匹配）"),
            )
        })
    }

    fn optional_declaration(
        &self,
        name: &str,
        pos: Position,
        kind: BindingKind,
    ) -> MirLowerResult<Option<&fan_hir::Declaration>> {
        let mut candidates = self.analysis.declarations.iter().filter(|declaration| {
            declaration.name == name && declaration.pos == pos && declaration.kind == kind
        });
        let first = candidates.next();
        if candidates.next().is_some() {
            return Err(self.error(
                pos,
                format!("{name} 在同一位置匹配多个 {kind:?} 声明，拒绝猜测身份"),
            ));
        }
        Ok(first)
    }

    fn declaration_binding(
        &self,
        id: DeclarationId,
        name: &str,
        pos: Position,
    ) -> MirLowerResult<BindingId> {
        let declaration = self
            .analysis
            .declarations
            .get(id.index as usize)
            .filter(|declaration| declaration.id == id && id.module == self.analysis.module)
            .ok_or_else(|| self.error(pos, format!("{name} 的声明 {id:?} 不在当前分析表中")))?;
        let binding = declaration
            .binding
            .ok_or_else(|| self.error(pos, format!("{name} 的声明 {id:?} 没有 BindingId")))?;
        if binding.module != self.analysis.module
            || self
                .analysis
                .bindings
                .get(binding.index as usize)
                .filter(|record| record.id == binding)
                .is_none()
        {
            return Err(self.error(
                pos,
                format!("{name} 的声明 {id:?} 指向不存在或跨模块的绑定 {binding:?}"),
            ));
        }
        Ok(binding)
    }

    fn find_reference(
        &self,
        name: &str,
        pos: Position,
        access: Access,
    ) -> MirLowerResult<&NameReference> {
        let mut candidates = self.analysis.references.iter().filter(|reference| {
            reference.name == name
                && reference.pos == pos
                && reference_access(reference) == Some(access)
        });
        let reference = candidates.next().ok_or_else(|| {
            self.error(
                pos,
                format!("找不到 {name} 的 {access:?} 名字引用（名字与位置必须唯一匹配）"),
            )
        })?;
        if candidates.next().is_some() {
            return Err(self.error(
                pos,
                format!("{name} 在同一位置匹配多个 {access:?} 引用，拒绝猜测身份"),
            ));
        }
        if reference.id.module != self.analysis.module
            || self
                .analysis
                .references
                .get(reference.id.index as usize)
                .filter(|record| record.id == reference.id)
                .is_none()
        {
            return Err(self.error(
                pos,
                format!("{name} 的引用 {:?} 与当前分析表不一致", reference.id),
            ));
        }
        self.reference_resolution(reference)?;
        Ok(reference)
    }

    fn reference_resolution<'a>(
        &self,
        reference: &'a NameReference,
    ) -> MirLowerResult<&'a Resolution> {
        if let Resolution::Resolved { binding, .. } = &reference.resolution {
            let binding_record = self.analysis.binding(*binding).ok_or_else(|| {
                self.error(
                    reference.pos,
                    format!("引用 {:?} 指向不存在的绑定 {binding:?}", reference.id),
                )
            })?;
            let declaration_id = binding_record.declaration;
            let declaration = self.analysis.declaration(declaration_id).ok_or_else(|| {
                self.error(
                    reference.pos,
                    format!("绑定 {binding:?} 的声明 {declaration_id:?} 不存在"),
                )
            })?;
            if declaration.binding != Some(*binding) {
                return Err(self.error(
                    reference.pos,
                    format!("绑定 {binding:?} 的所属声明未指回该绑定"),
                ));
            }
        }
        Ok(&reference.resolution)
    }
}

fn reference_access(reference: &NameReference) -> Option<Access> {
    match &reference.resolution {
        Resolution::Resolved { access, .. } | Resolution::RuntimeFallback { access } => {
            Some(*access)
        }
        Resolution::ImportedMember { .. }
        | Resolution::NativeAlias { .. }
        | Resolution::SpecialCall { .. }
        | Resolution::DynamicMember { .. } => None,
    }
}

fn statement_position(stmt: &HirStmt) -> Position {
    match stmt {
        HirStmt::Return(_, pos)
        | HirStmt::Spawn { pos, .. }
        | HirStmt::Defer { pos, .. }
        | HirStmt::Break(pos)
        | HirStmt::Continue(pos)
        | HirStmt::Let { pos, .. }
        | HirStmt::NoInitDecl { pos, .. }
        | HirStmt::Assign { pos, .. }
        | HirStmt::CompoundAssign { pos, .. }
        | HirStmt::If { pos, .. }
        | HirStmt::While { pos, .. }
        | HirStmt::Repeat { pos, .. }
        | HirStmt::Times { pos, .. }
        | HirStmt::ForEach { pos, .. }
        | HirStmt::Switch { pos, .. }
        | HirStmt::FieldAssign { pos, .. }
        | HirStmt::IndexAssign { pos, .. }
        | HirStmt::MultiDecl { pos, .. }
        | HirStmt::MultiAssign { pos, .. }
        | HirStmt::Import { pos, .. }
        | HirStmt::ImplicitAssign { pos, .. } => *pos,
        HirStmt::Expr(expr) => expr.pos(),
        HirStmt::Block(body) => body.first().map(statement_position).unwrap_or_default(),
    }
}

fn stmt_kind(stmt: &HirStmt) -> &'static str {
    match stmt {
        HirStmt::Return(..) => "Return",
        HirStmt::Expr(_) => "Expr",
        HirStmt::Spawn { .. } => "Spawn",
        HirStmt::Defer { .. } => "Defer",
        HirStmt::Let { .. } => "Let",
        HirStmt::NoInitDecl { .. } => "NoInitDecl",
        HirStmt::Assign { .. } => "Assign",
        HirStmt::CompoundAssign { .. } => "CompoundAssign",
        HirStmt::Block(_) => "Block",
        HirStmt::If { .. } => "If",
        HirStmt::While { .. } => "While",
        HirStmt::Repeat { .. } => "Repeat",
        HirStmt::Break(_) => "Break",
        HirStmt::Continue(_) => "Continue",
        HirStmt::Times { .. } => "Times",
        HirStmt::ForEach { .. } => "ForEach",
        HirStmt::Switch { .. } => "Switch",
        HirStmt::FieldAssign { .. } => "FieldAssign",
        HirStmt::IndexAssign { .. } => "IndexAssign",
        HirStmt::MultiDecl { .. } => "MultiDecl",
        HirStmt::MultiAssign { .. } => "MultiAssign",
        HirStmt::Import { .. } => "Import",
        HirStmt::ImplicitAssign { .. } => "ImplicitAssign",
    }
}

fn expr_kind(expr: &HirExpr) -> &'static str {
    match expr {
        HirExpr::Int(..) => "Int",
        HirExpr::Ident { .. } => "Ident",
        HirExpr::Call { .. } => "Call",
        HirExpr::IndirectCall { .. } => "IndirectCall",
        HirExpr::Function { .. } => "Function",
        HirExpr::Spawn { .. } => "Spawn",
        HirExpr::Binary { .. } => "Binary",
        HirExpr::Str(..) => "Str",
        HirExpr::InterpStr { .. } => "InterpStr",
        HirExpr::Bool(..) => "Bool",
        HirExpr::Nil(_) => "Nil",
        HirExpr::Float(..) => "Float",
        HirExpr::Char(..) => "Char",
        HirExpr::Unary { .. } => "Unary",
        HirExpr::Update { .. } => "Update",
        HirExpr::Member { .. } => "Member",
        HirExpr::Index { .. } => "Index",
        HirExpr::MethodCall { .. } => "MethodCall",
        HirExpr::MemberMixfixCall { .. } => "MemberMixfixCall",
        HirExpr::ImplicitReceiverCall { .. } => "ImplicitReceiverCall",
        HirExpr::MaybeCall { .. } => "MaybeCall",
        HirExpr::Array { .. } => "Array",
        HirExpr::Tuple { .. } => "Tuple",
        HirExpr::Dict { .. } => "Dict",
        HirExpr::Slice { .. } => "Slice",
        HirExpr::Composite { .. } => "Composite",
        HirExpr::Spread { .. } => "Spread",
        HirExpr::TypeTest { .. } => "TypeTest",
        HirExpr::TypeCast { .. } => "TypeCast",
        HirExpr::Through { .. } => "Through",
    }
}

#[cfg(test)]
mod tests {
    use fan_hir::{analyze_bindings, AnalysisModuleId, ReferenceId};

    use super::*;
    use crate::{validate_module, MirModule};

    const MODULE: AnalysisModuleId = AnalysisModuleId(21);
    const FUNCTION: MirFunctionId = MirFunctionId {
        module: MODULE,
        index: 4,
    };

    fn fixture(source: &str) -> (HirProgram, BindingAnalysis) {
        let (program, errors) = fan_parser::parse_program(source);
        assert!(errors.is_empty(), "解析失败：{errors:?}\n源码：{source}");
        let hir = fan_hir::lower_program(&program).expect("HIR 应降级成功");
        let analysis = analyze_bindings(&hir, MODULE).expect("绑定分析应成功");
        (hir, analysis)
    }

    fn lower_first(
        program: &HirProgram,
        analysis: &BindingAnalysis,
    ) -> MirLowerResult<MirFunction> {
        lower_straight_line_function(program, analysis, 0, FUNCTION)
    }

    fn module_with(function: MirFunction, analysis: BindingAnalysis) -> MirModule {
        MirModule {
            module: MODULE,
            bindings: analysis,
            functions: vec![function],
        }
    }

    fn reference_name(analysis: &BindingAnalysis, id: ReferenceId) -> &str {
        &analysis
            .references
            .iter()
            .find(|reference| reference.id == id)
            .expect("引用存在")
            .name
    }

    fn summary(function: &MirFunction, analysis: &BindingAnalysis) -> Vec<String> {
        let block = &function.blocks[0];
        block
            .instructions
            .iter()
            .map(|instruction| {
                let result = instruction.result.map(|id| id.index);
                match &instruction.kind {
                    MirInstructionKind::Constant(constant) => {
                        let text = match constant {
                            MirConstant::Int(value) => value.to_string(),
                            MirConstant::Float(value) => value.to_string(),
                            MirConstant::Bool(value) => value.to_string(),
                            MirConstant::Str(value) => format!("{value:?}"),
                            MirConstant::Char(value) => format!("{value:?}"),
                            MirConstant::Nil => "nil".to_string(),
                        };
                        format!("const {text} -> v{}", result.unwrap())
                    }
                    MirInstructionKind::Unary { op, operand } => {
                        format!("unary {op} v{} -> v{}", operand.index, result.unwrap())
                    }
                    MirInstructionKind::Binary { op, left, right } => format!(
                        "binary {op} v{} v{} -> v{}",
                        left.index,
                        right.index,
                        result.unwrap()
                    ),
                    MirInstructionKind::Load { reference } => format!(
                        "load {} -> v{}",
                        reference_name(analysis, *reference),
                        result.unwrap()
                    ),
                    MirInstructionKind::Store { reference, value } => format!(
                        "store {} v{}",
                        reference_name(analysis, *reference),
                        value.index
                    ),
                    MirInstructionKind::Declare {
                        declaration,
                        binding,
                        value,
                    } => format!(
                        "declare d{} b{} v{}",
                        declaration.index, binding.index, value.index
                    ),
                    MirInstructionKind::Call { .. } => "call".to_string(),
                    MirInstructionKind::IndirectCall { .. } => "indirect-call".to_string(),
                }
            })
            .collect()
    }

    fn return_values(function: &MirFunction) -> Vec<u32> {
        match function.blocks[0].terminator.as_ref().unwrap() {
            MirTerminator::Return { values, .. } => {
                values.iter().map(|value| value.index).collect()
            }
            other => panic!("应为 Return，实际为 {other:?}"),
        }
    }

    fn assert_rejected(source: &str, fragment: &str) {
        let (program, analysis) = fixture(source);
        let error = lower_first(&program, &analysis).expect_err("应明确拒绝");
        let text = error.to_string();
        assert!(text.contains(fragment), "错误应包含 {fragment:?}：{text}");
        assert!(error.pos.is_some(), "应有可用源码位置：{text}");
    }

    #[test]
    fn 直线函数生成按求值顺序排列的指令并通过验证() {
        let source = "定义 函数 计算(任意 x)\n变量 y = x 加 1\ny = y 乘 2\n3\n返回 -y\n结束\n";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = summary(&function, &analysis);
        assert_eq!(
            instructions,
            vec![
                "load x -> v1",
                "const 1 -> v2",
                "binary 加 v1 v2 -> v3",
                "declare d2 b2 v3",
                "load y -> v4",
                "const 2 -> v5",
                "binary 乘 v4 v5 -> v6",
                "store y v6",
                "const 3 -> v7",
                "load y -> v8",
                "unary - v8 -> v9",
            ]
        );
        assert_eq!(function.params[0].value.index, 0);
        assert_eq!(function.params[0].name, "x");
        assert_eq!(return_values(&function), vec![9]);
        assert_eq!(function.pos, program.functions[0].pos);
        assert_eq!(function.visibility, program.functions[0].visibility);

        let module = module_with(function.clone(), analysis.clone());
        validate_module(&module).unwrap();
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
    }

    #[test]
    fn 无初值隐式声明已有赋值和空返回保持各自语义() {
        let source = "\
变量 基数 = 7
定义 函数 f()
变量 x
未知 = 1
基数 = 9
x = 5
返回 空
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = summary(&function, &analysis);
        assert_eq!(instructions.len(), 9, "{instructions:#?}");
        assert_eq!(instructions[0], "const nil -> v0");
        assert!(
            instructions[1].starts_with("declare d2 b2 v0"),
            "{instructions:#?}"
        );
        assert_eq!(instructions[2], "const 1 -> v1");
        assert!(
            instructions[3].starts_with("declare d3 b3 v1"),
            "{instructions:#?}"
        );
        assert_eq!(instructions[4], "const 9 -> v2");
        assert_eq!(instructions[5], "store 基数 v2");
        assert_eq!(instructions[6], "const 5 -> v3");
        assert_eq!(instructions[7], "store x v3");
        assert_eq!(instructions[8], "const nil -> v4");
        assert_eq!(return_values(&function), vec![4]);
        let module = module_with(function.clone(), analysis.clone());
        validate_module(&module).unwrap();

        let mut fallback_analysis = analysis.clone();
        let reference = fallback_analysis
            .references
            .iter_mut()
            .find(|reference| {
                reference.name == "基数"
                    && matches!(
                        reference.resolution,
                        Resolution::Resolved {
                            access: Access::Write,
                            ..
                        }
                    )
            })
            .unwrap();
        reference.resolution = Resolution::RuntimeFallback {
            access: Access::Write,
        };
        let fallback = lower_first(&program, &fallback_analysis).unwrap();
        assert!(summary(&fallback, &fallback_analysis)
            .iter()
            .any(|line| line == "store 基数 v2"));
        validate_module(&module_with(fallback, fallback_analysis)).unwrap();

        let unknown = "定义 函数 f()\n返回 未知全局\n结束\n";
        let (program, analysis) = fixture(unknown);
        let function = lower_first(&program, &analysis).unwrap();
        assert!(summary(&function, &analysis)[0].starts_with("load 未知全局 -> v0"));
        assert_eq!(function.blocks[0].instructions.len(), 1);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 无返回时补nil且重复降级相等() {
        let source = "定义 函数 f()\n1 加 2\n结束\n";
        let (program, analysis) = fixture(source);
        let first = lower_first(&program, &analysis).unwrap();
        let second = lower_first(&program, &analysis).unwrap();
        assert_eq!(first, second);
        let instructions = summary(&first, &analysis);
        assert_eq!(instructions.len(), 4, "{instructions:#?}");
        assert_eq!(instructions[3], "const nil -> v3");
        assert_eq!(return_values(&first), vec![3]);
        validate_module(&module_with(first, analysis)).unwrap();
    }

    #[test]
    fn 六类字面量均保留值并通过验证() {
        let source = "\
定义 函数 f()
变量 i = 42
变量 比值 = 2.5
变量 b = 真
变量 s = \"你好\"
变量 c = '中'
变量 n = 空
返回 i
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = summary(&function, &analysis);
        let constants: Vec<_> = instructions
            .iter()
            .filter(|line| line.starts_with("const "))
            .map(|line| line.split(" ->").next().unwrap())
            .collect();
        assert_eq!(
            constants,
            vec![
                "const 42",
                "const 2.5",
                "const true",
                "const \"你好\"",
                "const '中'",
                "const nil"
            ]
        );
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 不支持的类型运算调用控制流和返回形态均显式失败() {
        let cases = [
            ("定义 函数 f(整数 x)\n返回 x\n结束\n", "类型化参数"),
            ("定义 函数 f(任意 x)\n返回 x 且 真\n结束\n", "短路"),
            (
                "定义 函数 f(任意 x)\n返回 打印(x)\n结束\n",
                "尚未支持表达式：Call",
            ),
            (
                "定义 函数 f(任意 x)\n返回 x[0]\n结束\n",
                "尚未支持表达式：Index",
            ),
            (
                "定义 函数 f(任意 x)\n如果 真 那么\n返回 x\n结束\n结束\n",
                "尚未支持语句：If",
            ),
            ("定义 函数 f(任意 x)\n返回 1, 2\n结束\n", "多值 Return"),
            (
                "定义 函数 f(任意 x)\n返回 x\nx = 1\n结束\n",
                "Return 只能位于",
            ),
        ];
        for (source, fragment) in cases {
            assert_rejected(source, fragment);
        }
    }

    #[test]
    fn 函数级元数据和参数边界显式失败() {
        let (mut program, analysis) = fixture("定义 函数 f(任意 x)\n返回 x\n结束\n");
        let original = program.functions[0].clone();

        program.functions[0].return_types = vec!["整数".to_string()];
        let error = lower_first(&program, &analysis).unwrap_err();
        assert!(error.to_string().contains("返回类型"), "{error}");

        program.functions[0] = original.clone();
        program.functions[0].params[0].default = Some(Box::new(HirExpr::Nil(Position::START)));
        assert!(lower_first(&program, &analysis)
            .unwrap_err()
            .to_string()
            .contains("默认参数"));

        program.functions[0] = original.clone();
        program.functions[0].params[0].variadic = true;
        assert!(lower_first(&program, &analysis)
            .unwrap_err()
            .to_string()
            .contains("可变参数"));

        program.functions[0] = original.clone();
        program.functions[0].mixfix = Some(fan_hir::HirMixfix {
            root: "f".to_string(),
            segments: vec!["f".to_string()],
            connectors: vec![String::new()],
            group_sizes: vec![1],
        });
        assert!(lower_first(&program, &analysis)
            .unwrap_err()
            .to_string()
            .contains("分段函数"));

        program.functions[0] = original;
        program.functions[0].tags.push(fan_hir::HirTag {
            type_name: "测试".to_string(),
            positional: vec![],
            named: vec![],
            pos: Position::START,
        });
        assert!(lower_first(&program, &analysis)
            .unwrap_err()
            .to_string()
            .contains("标签"));
    }

    #[test]
    fn 无效下标模块和歧义身份不panic() {
        let (program, mut analysis) = fixture("定义 函数 f(任意 x)\n变量 y = x\n返回 y\n结束\n");
        assert!(lower_straight_line_function(&program, &analysis, 99, FUNCTION).is_err());
        let other = MirFunctionId {
            module: AnalysisModuleId(99),
            ..FUNCTION
        };
        assert!(lower_straight_line_function(&program, &analysis, 0, other).is_err());

        let original = analysis.references.clone();
        analysis.references.push(original[0].clone());
        let error = lower_first(&program, &analysis).unwrap_err();
        assert!(error.to_string().contains("多个"), "{error}");

        analysis.references = original;
        analysis.references.clear();
        let error = lower_first(&program, &analysis).unwrap_err();
        assert!(error.to_string().contains("找不到"), "{error}");

        let mut analysis = fixture("定义 函数 f(任意 x)\n变量 y = x\n返回 y\n结束\n").1;
        let duplicate = analysis.declarations[1].clone();
        analysis.declarations.push(duplicate);
        let error = lower_first(&program, &analysis).unwrap_err();
        assert!(error.to_string().contains("多个"), "{error}");
    }
}
