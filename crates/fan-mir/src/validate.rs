//! MIR 结构验证：只检查 ID、定义/使用、块边和引用边界，不做类型或链接检查。

use std::collections::BTreeSet;

use fan_ast::Position;
use fan_hir::{BindingId, BindingKind, DeclarationId, ReferenceId};

use crate::model::{
    MirBlock, MirBlockId, MirFunction, MirFunctionId, MirInstruction, MirInstructionKind,
    MirModule, MirTerminator, MirValueId,
};

/// 损坏或不一致 MIR 的结构错误；不是运行时未定义名字错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirValidationError {
    pub message: String,
    pub pos: Option<Position>,
    pub function: Option<MirFunctionId>,
    pub block: Option<MirBlockId>,
    pub value: Option<MirValueId>,
    pub reference: Option<ReferenceId>,
}

impl MirValidationError {
    fn new(message: impl Into<String>, pos: Position) -> Self {
        Self {
            message: message.into(),
            pos: Some(pos),
            function: None,
            block: None,
            value: None,
            reference: None,
        }
    }

    fn in_function(mut self, function: MirFunctionId) -> Self {
        self.function = Some(function);
        self
    }

    fn in_block(mut self, block: MirBlockId) -> Self {
        self.block = Some(block);
        self
    }

    fn with_value(mut self, value: MirValueId) -> Self {
        self.value = Some(value);
        self
    }

    fn with_reference(mut self, reference: ReferenceId) -> Self {
        self.reference = Some(reference);
        self
    }
}

impl std::fmt::Display for MirValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(function) = self.function {
            write!(f, "{function}: ")?;
        }
        if let Some(block) = self.block {
            write!(f, "{block}: ")?;
        }
        if let Some(pos) = self.pos {
            if pos.line != 0 || pos.column != 0 {
                write!(f, "{}:{}: ", pos.line, pos.column)?;
            }
        }
        write!(f, "{}", self.message)?;
        if let Some(value) = self.value {
            write!(f, " ({value})")?;
        }
        if let Some(reference) = self.reference {
            write!(f, " (reference {}:{})", reference.module.0, reference.index)?;
        }
        Ok(())
    }
}

impl std::error::Error for MirValidationError {}

pub type MirValidationResult<T> = Result<T, MirValidationError>;

/// 验证一个模块。重复调用按向量顺序处理，不依赖哈希或指针顺序。
pub fn validate_module(module: &MirModule) -> MirValidationResult<()> {
    if module.module != module.bindings.module {
        return Err(MirValidationError::new(
            format!(
                "MIR 模块 {:?} 与绑定分析模块 {:?} 不一致",
                module.module, module.bindings.module
            ),
            Position::default(),
        ));
    }

    let mut functions = BTreeSet::new();
    let mut function_declarations = BTreeSet::new();
    for function in &module.functions {
        if function.id.module != module.module {
            return Err(MirValidationError::new(
                format!("函数 {} 不属于模块 {:?}", function.id, module.module),
                Position::default(),
            ));
        }
        if !functions.insert(function.id) {
            return Err(MirValidationError::new(
                format!("重复函数 ID {}", function.id),
                Position::default(),
            ));
        }
        if !function_declarations.insert(function.declaration) {
            return Err(MirValidationError::new(
                format!(
                    "多个 MIR 函数复用声明 {:?}，无法无歧义定位调用目标",
                    function.declaration
                ),
                function.pos,
            )
            .in_function(function.id));
        }
        validate_function(module, function)?;
    }
    Ok(())
}

fn validate_function(module: &MirModule, function: &MirFunction) -> MirValidationResult<()> {
    let mut values = BTreeSet::new();

    validate_function_declaration(module, function)?;
    if function
        .params
        .iter()
        .enumerate()
        .any(|(index, param)| param.variadic && index + 1 != function.params.len())
    {
        return Err(
            MirValidationError::new("只有最后一个参数可以设置 variadic", function.pos)
                .in_function(function.id),
        );
    }
    for param in &function.params {
        ensure_value_in_function(function, param.value, Position::default())?;
        if !values.insert(param.value) {
            return Err(MirValidationError::new(
                format!("参数值 {} 重复定义", param.value),
                Position::default(),
            )
            .in_function(function.id)
            .with_value(param.value));
        }
        validate_param_binding(module, function, param.binding)?;
    }

    if function.blocks.is_empty() {
        return Err(
            MirValidationError::new("函数没有入口基本块", Position::default())
                .in_function(function.id),
        );
    }

    let mut blocks = BTreeSet::new();
    for block in &function.blocks {
        ensure_block_in_function(function, block.id, Position::default())?;
        if !blocks.insert(block.id) {
            return Err(MirValidationError::new(
                format!("重复基本块 ID {}", block.id),
                Position::default(),
            )
            .in_function(function.id)
            .in_block(block.id));
        }

        for instruction in &block.instructions {
            validate_result_shape(function, block, instruction)?;
            if let Some(value) = instruction.result {
                ensure_value_in_function(function, value, instruction.pos)?;
                if !values.insert(value) {
                    return Err(MirValidationError::new(
                        format!("指令结果 {value} 重复定义"),
                        instruction.pos,
                    )
                    .in_function(function.id)
                    .in_block(block.id)
                    .with_value(value));
                }
            }
            if let MirInstructionKind::Declare {
                declaration,
                binding,
                ..
            } = &instruction.kind
            {
                validate_declaration_binding(
                    module,
                    function,
                    instruction.pos,
                    *declaration,
                    *binding,
                    "声明",
                )?;
            }
            if let Some(reference) = instruction_reference(instruction) {
                validate_reference(module, function, block, instruction.pos, reference)?;
            }
            if let MirInstructionKind::Call {
                reference,
                target: Some(target),
                ..
            } = &instruction.kind
            {
                validate_call_target(
                    module,
                    function,
                    block,
                    instruction.pos,
                    *reference,
                    *target,
                )?;
            }
        }
    }

    // 先收集全部定义，再检查使用；当前不要求 SSA 支配或初始化顺序。
    for block in &function.blocks {
        for instruction in &block.instructions {
            validate_phi_predecessors(function, block, instruction, &blocks)?;
            for used in instruction_values(instruction) {
                ensure_defined(function, block, used, &values, instruction.pos)?;
            }
        }
        validate_terminator(function, block, &blocks, &values)?;
    }

    Ok(())
}

fn validate_function_declaration(
    module: &MirModule,
    function: &MirFunction,
) -> MirValidationResult<()> {
    let declaration_id = function.declaration;
    let error =
        |message: String| MirValidationError::new(message, function.pos).in_function(function.id);
    if declaration_id.module != module.module {
        return Err(error(format!(
            "函数声明 {declaration_id:?} 不属于模块 {:?}",
            module.module
        )));
    }
    let declaration = module
        .bindings
        .declaration(declaration_id)
        .filter(|declaration| declaration.id == declaration_id)
        .ok_or_else(|| error(format!("函数声明 {declaration_id:?} 不存在")))?;
    if declaration.kind != BindingKind::RootFunction || declaration.name != function.name {
        return Err(error(format!(
            "函数声明 {declaration_id:?} 不是名为 {} 的 RootFunction",
            function.name
        )));
    }
    let binding = declaration
        .binding
        .ok_or_else(|| error(format!("函数声明 {declaration_id:?} 没有 BindingId")))?;
    validate_declaration_binding(
        module,
        function,
        function.pos,
        declaration_id,
        binding,
        "函数声明",
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_call_target(
    module: &MirModule,
    function: &MirFunction,
    block: &MirBlock,
    pos: Position,
    reference_id: ReferenceId,
    target: DeclarationId,
) -> MirValidationResult<()> {
    let error = |message: String| {
        MirValidationError::new(message, pos)
            .in_function(function.id)
            .in_block(block.id)
            .with_reference(reference_id)
    };
    let reference = module
        .bindings
        .references
        .get(reference_id.index as usize)
        .filter(|reference| reference.id == reference_id)
        .ok_or_else(|| error(format!("Call 引用 {reference_id:?} 不存在")))?;
    let fan_hir::Resolution::Resolved {
        binding: reference_binding,
        access: fan_hir::Access::Call,
        ..
    } = &reference.resolution
    else {
        return Err(error(
            "带直接 target 的 Call 必须是 Resolved Call 引用".to_string(),
        ));
    };

    if target.module != module.module {
        return Err(error(format!(
            "Call target {target:?} 不属于模块 {:?}",
            module.module
        )));
    }
    let declaration = module
        .bindings
        .declaration(target)
        .filter(|declaration| declaration.id == target)
        .ok_or_else(|| error(format!("Call target {target:?} 不存在")))?;
    if declaration.kind != BindingKind::RootFunction {
        return Err(error(format!("Call target {target:?} 不是 RootFunction")));
    }
    let target_binding = declaration
        .binding
        .ok_or_else(|| error(format!("Call target {target:?} 没有 BindingId")))?;
    if target_binding != *reference_binding {
        return Err(error(format!(
            "Call target {target:?} 的绑定 {target_binding:?} 与引用绑定 {reference_binding:?} 不一致"
        )));
    }
    validate_declaration_binding(module, function, pos, target, target_binding, "Call target")
}

fn validate_param_binding(
    module: &MirModule,
    function: &MirFunction,
    binding_id: BindingId,
) -> MirValidationResult<()> {
    let binding = module
        .bindings
        .binding(binding_id)
        .filter(|binding| binding.id == binding_id)
        .ok_or_else(|| {
            MirValidationError::new(
                format!("参数绑定 {binding_id:?} 不存在或模块不匹配"),
                Position::default(),
            )
            .in_function(function.id)
        })?;
    validate_declaration_binding(
        module,
        function,
        Position::default(),
        binding.declaration,
        binding_id,
        "参数绑定",
    )
}

fn validate_declaration_binding(
    module: &MirModule,
    function: &MirFunction,
    pos: Position,
    declaration_id: DeclarationId,
    binding_id: BindingId,
    label: &str,
) -> MirValidationResult<()> {
    let error = |message: String| MirValidationError::new(message, pos).in_function(function.id);
    if declaration_id.module != module.module || binding_id.module != module.module {
        return Err(error(format!(
            "{label}的声明 {declaration_id:?} 或绑定 {binding_id:?} 不属于模块 {:?}",
            module.module
        )));
    }
    let declaration = module
        .bindings
        .declaration(declaration_id)
        .filter(|declaration| declaration.id == declaration_id)
        .ok_or_else(|| error(format!("{label}声明 {declaration_id:?} 不存在")))?;
    if declaration.binding != Some(binding_id) {
        return Err(error(format!(
            "{label}声明 {declaration_id:?} 未指向绑定 {binding_id:?}"
        )));
    }
    let binding_record = module
        .bindings
        .binding(binding_id)
        .filter(|binding| binding.id == binding_id)
        .ok_or_else(|| error(format!("{label}绑定 {binding_id:?} 不存在")))?;
    if binding_record.declaration != declaration_id {
        return Err(error(format!(
            "{label}绑定 {binding_id:?} 未回指声明 {declaration_id:?}"
        )));
    }
    Ok(())
}

fn validate_result_shape(
    function: &MirFunction,
    block: &MirBlock,
    instruction: &MirInstruction,
) -> MirValidationResult<()> {
    let expects_result = !matches!(
        instruction.kind,
        MirInstructionKind::Store { .. }
            | MirInstructionKind::Declare { .. }
            | MirInstructionKind::IndexSet { .. }
            | MirInstructionKind::TupleCheckLen { .. }
    );
    let has_result = instruction.result.is_some();
    if expects_result == has_result {
        return Ok(());
    }
    let message = if expects_result {
        "该指令必须有结果 ValueId"
    } else {
        "Store/Declare/IndexSet 不得产生结果 ValueId"
    };
    Err(MirValidationError::new(message, instruction.pos)
        .in_function(function.id)
        .in_block(block.id))
}

fn validate_reference(
    module: &MirModule,
    function: &MirFunction,
    block: &MirBlock,
    pos: Position,
    reference: ReferenceId,
) -> MirValidationResult<()> {
    let valid = reference.module == module.module
        && module
            .bindings
            .references
            .get(reference.index as usize)
            .is_some_and(|record| record.id == reference);
    if valid {
        Ok(())
    } else {
        Err(
            MirValidationError::new(format!("名字引用 {reference:?} 不存在"), pos)
                .in_function(function.id)
                .in_block(block.id)
                .with_reference(reference),
        )
    }
}

fn validate_terminator(
    function: &MirFunction,
    block: &MirBlock,
    blocks: &BTreeSet<MirBlockId>,
    values: &BTreeSet<MirValueId>,
) -> MirValidationResult<()> {
    let Some(terminator) = &block.terminator else {
        return Err(
            MirValidationError::new("基本块缺少终止符", Position::default())
                .in_function(function.id)
                .in_block(block.id),
        );
    };
    let pos = terminator.pos();
    let check_target = |target: MirBlockId| -> MirValidationResult<()> {
        ensure_block_in_function(function, target, pos)?;
        if blocks.contains(&target) {
            Ok(())
        } else {
            Err(
                MirValidationError::new(format!("跳转目标 {target} 不存在"), pos)
                    .in_function(function.id)
                    .in_block(block.id),
            )
        }
    };
    match terminator {
        MirTerminator::Jump { target, .. } => check_target(*target),
        MirTerminator::Branch {
            condition,
            then_block,
            else_block,
            ..
        } => {
            ensure_defined(function, block, *condition, values, pos)?;
            check_target(*then_block)?;
            check_target(*else_block)
        }
        MirTerminator::Return {
            values: returned, ..
        } => {
            for value in returned {
                ensure_defined(function, block, *value, values, pos)?;
            }
            Ok(())
        }
    }
}

fn validate_phi_predecessors(
    function: &MirFunction,
    current: &MirBlock,
    instruction: &MirInstruction,
    blocks: &BTreeSet<MirBlockId>,
) -> MirValidationResult<()> {
    let MirInstructionKind::Phi { inputs } = &instruction.kind else {
        return Ok(());
    };
    let mut seen = BTreeSet::new();
    for input in inputs {
        ensure_block_in_function(function, input.block, instruction.pos)?;
        if !seen.insert(input.block) {
            return Err(MirValidationError::new(
                format!("Phi 的来源块 {} 重复", input.block),
                instruction.pos,
            )
            .in_function(function.id)
            .in_block(current.id)
            .with_value(input.value));
        }
        let source = blocks
            .iter()
            .find(|block_id| *block_id == &input.block)
            .and_then(|id| function.blocks.iter().find(|block| block.id == *id))
            .ok_or_else(|| {
                MirValidationError::new(
                    format!("Phi 来源块 {} 不存在", input.block),
                    instruction.pos,
                )
                .in_function(function.id)
                .in_block(current.id)
            })?;
        let reaches = source.terminator.as_ref().is_some_and(|terminator| {
            terminator_targets(terminator)
                .into_iter()
                .any(|target| target == current.id)
        });
        if !reaches {
            return Err(MirValidationError::new(
                format!(
                    "Phi 来源块 {} 没有直接到达当前块 {}",
                    input.block, current.id
                ),
                instruction.pos,
            )
            .in_function(function.id)
            .in_block(current.id)
            .with_value(input.value));
        }
    }
    Ok(())
}

fn terminator_targets(terminator: &MirTerminator) -> Vec<MirBlockId> {
    match terminator {
        MirTerminator::Jump { target, .. } => vec![*target],
        MirTerminator::Branch {
            then_block,
            else_block,
            ..
        } => vec![*then_block, *else_block],
        MirTerminator::Return { .. } => Vec::new(),
    }
}

fn ensure_defined(
    function: &MirFunction,
    block: &MirBlock,
    value: MirValueId,
    values: &BTreeSet<MirValueId>,
    pos: Position,
) -> MirValidationResult<()> {
    ensure_value_in_function(function, value, pos)?;
    if values.contains(&value) {
        Ok(())
    } else {
        Err(
            MirValidationError::new(format!("使用了未定义的值 {value}"), pos)
                .in_function(function.id)
                .in_block(block.id)
                .with_value(value),
        )
    }
}

fn ensure_value_in_function(
    function: &MirFunction,
    value: MirValueId,
    pos: Position,
) -> MirValidationResult<()> {
    if value.module == function.id.module && value.function == function.id.index {
        Ok(())
    } else {
        Err(
            MirValidationError::new(format!("值 {value} 不属于函数 {}", function.id), pos)
                .in_function(function.id)
                .with_value(value),
        )
    }
}

fn ensure_block_in_function(
    function: &MirFunction,
    block: MirBlockId,
    pos: Position,
) -> MirValidationResult<()> {
    if block.module == function.id.module && block.function == function.id.index {
        Ok(())
    } else {
        Err(
            MirValidationError::new(format!("基本块 {block} 不属于函数 {}", function.id), pos)
                .in_function(function.id)
                .in_block(block),
        )
    }
}

fn instruction_reference(instruction: &MirInstruction) -> Option<ReferenceId> {
    match &instruction.kind {
        MirInstructionKind::Load { reference }
        | MirInstructionKind::Store { reference, .. }
        | MirInstructionKind::Call { reference, .. } => Some(*reference),
        _ => None,
    }
}

fn instruction_values(instruction: &MirInstruction) -> Vec<MirValueId> {
    match &instruction.kind {
        MirInstructionKind::Unary { operand, .. }
        | MirInstructionKind::Stringify { operand }
        | MirInstructionKind::TypeTest { operand, .. }
        | MirInstructionKind::TypeCast { operand, .. } => vec![*operand],
        MirInstructionKind::Binary { left, right, .. } => vec![*left, *right],
        MirInstructionKind::Store { value, .. } | MirInstructionKind::Declare { value, .. } => {
            vec![*value]
        }
        MirInstructionKind::Call { args, .. } => args.iter().map(|arg| arg.value).collect(),
        MirInstructionKind::IndirectCall { callee, args } => {
            let mut values = Vec::with_capacity(args.len() + 1);
            values.push(*callee);
            values.extend(args);
            values
        }
        MirInstructionKind::ArrayLiteral { elements } => elements.clone(),
        MirInstructionKind::DictLiteral { entries } => entries
            .iter()
            .flat_map(|entry| [entry.key, entry.value])
            .collect(),
        MirInstructionKind::ArrayConcat { left, right }
        | MirInstructionKind::DictMerge { left, right } => vec![*left, *right],
        MirInstructionKind::ArrayLen { target } => vec![*target],
        MirInstructionKind::ArraySlice { target, low, high } => {
            let mut values = vec![*target];
            values.extend(low.iter().chain(high.iter()).copied());
            values
        }
        MirInstructionKind::IterGet { target, index, .. } => vec![*target, *index],
        MirInstructionKind::IndexGet { target, index } => vec![*target, *index],
        MirInstructionKind::TupleCheckLen { target, .. }
        | MirInstructionKind::TupleGet { target, .. } => vec![*target],
        MirInstructionKind::IndexSet {
            target,
            index,
            value,
        } => vec![*target, *index, *value],
        MirInstructionKind::Phi { inputs } => inputs.iter().map(|input| input.value).collect(),
        MirInstructionKind::Constant(_) | MirInstructionKind::Load { .. } => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use fan_ast::Position;
    use fan_hir::{analyze_bindings, Access, AnalysisModuleId, Resolution};

    use super::*;
    use crate::{MirConstant, MirDictEntry, MirParam, MirPhiArg};

    const MODULE: AnalysisModuleId = AnalysisModuleId(7);
    const POS: Position = Position::START;

    fn function_id() -> MirFunctionId {
        MirFunctionId {
            module: MODULE,
            index: 0,
        }
    }

    fn block_id(index: u32) -> MirBlockId {
        MirBlockId {
            module: MODULE,
            function: 0,
            index,
        }
    }

    fn value_id(index: u32) -> MirValueId {
        MirValueId {
            module: MODULE,
            function: 0,
            index,
        }
    }

    fn instruction(result: Option<MirValueId>, kind: MirInstructionKind) -> MirInstruction {
        MirInstruction {
            result,
            kind,
            pos: POS,
        }
    }

    fn constant(index: u32, value: i64) -> MirInstruction {
        instruction(
            Some(value_id(index)),
            MirInstructionKind::Constant(MirConstant::Int(value)),
        )
    }

    fn block(
        index: u32,
        instructions: Vec<MirInstruction>,
        terminator: Option<MirTerminator>,
    ) -> MirBlock {
        MirBlock {
            id: block_id(index),
            instructions,
            terminator,
        }
    }

    fn return_block(index: u32, values: Vec<MirValueId>) -> MirBlock {
        block(
            index,
            Vec::new(),
            Some(MirTerminator::Return { values, pos: POS }),
        )
    }

    fn module_with(mut functions: Vec<MirFunction>) -> MirModule {
        let mut bindings = fan_hir::BindingAnalysis {
            module: MODULE,
            ..Default::default()
        };
        for (index, function) in functions.iter_mut().enumerate() {
            let declaration = DeclarationId {
                module: MODULE,
                index: index as u32,
            };
            let binding = BindingId {
                module: MODULE,
                index: index as u32,
            };
            function.declaration = declaration;
            bindings.declarations.push(fan_hir::Declaration {
                id: declaration,
                name: function.name.clone(),
                kind: BindingKind::RootFunction,
                pos: function.pos,
                scope: None,
                binding: Some(binding),
                exported: false,
                native_spec: None,
                entry_value: true,
            });
            bindings.bindings.push(fan_hir::Binding {
                id: binding,
                name: function.name.clone(),
                kind: BindingKind::RootFunction,
                declaration,
                scope: fan_hir::ScopeId {
                    module: MODULE,
                    index: 0,
                },
                root: true,
                import_path: None,
            });
        }
        MirModule {
            module: MODULE,
            bindings,
            functions,
        }
    }

    fn function_with(blocks: Vec<MirBlock>) -> MirFunction {
        MirFunction {
            id: function_id(),
            declaration: DeclarationId {
                module: MODULE,
                index: 0,
            },
            name: "f".to_string(),
            visibility: fan_hir::HirVisibility::File,
            params: Vec::new(),
            return_types: Vec::new(),
            tags: Vec::new(),
            pos: POS,
            blocks,
        }
    }

    fn assert_invalid(module: &MirModule, fragment: &str) {
        let error = validate_module(module).expect_err("损坏 MIR 必须验证失败");
        let text = error.to_string();
        assert!(text.contains(fragment), "错误应包含 {fragment:?}：{text}");
        assert!(error.pos.is_some() || error.function.is_some());
    }

    fn analyzed_module(source: &str) -> MirModule {
        let (program, errors) = fan_parser::parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = fan_hir::lower_program(&program).expect("HIR 应降级成功");
        let analysis = analyze_bindings(&hir, MODULE).expect("绑定分析应成功");
        let declaration = analysis
            .declarations
            .iter()
            .find(|declaration| declaration.kind == BindingKind::RootFunction)
            .expect("源码应有根函数声明");
        let mut function = function_with(vec![return_block(0, Vec::new())]);
        function.declaration = declaration.id;
        function.name = declaration.name.clone();
        MirModule {
            module: MODULE,
            bindings: analysis,
            functions: vec![function],
        }
    }

    #[test]
    fn 最小返回与显式控制流块通过且结果稳定() {
        let mut module = module_with(vec![function_with(vec![block(
            0,
            vec![constant(0, 42)],
            Some(MirTerminator::Return {
                values: vec![value_id(0)],
                pos: POS,
            }),
        )])]);
        validate_module(&module).unwrap();
        validate_module(&module).unwrap();

        let function = &mut module.functions[0];
        function.blocks = vec![
            block(
                0,
                vec![constant(0, 1)],
                Some(MirTerminator::Branch {
                    condition: value_id(0),
                    then_block: block_id(1),
                    else_block: block_id(2),
                    pos: POS,
                }),
            ),
            block(
                1,
                Vec::new(),
                Some(MirTerminator::Jump {
                    target: block_id(2),
                    pos: POS,
                }),
            ),
            return_block(2, Vec::new()),
        ];
        validate_module(&module).unwrap();
    }

    #[test]
    fn 同一绑定可多次存储且参数值不要求使用() {
        let source = "定义 函数 f(整数 x)\n变量 y = 1\ny = 2\n返回 y\n结束\n";
        let mut module = analyzed_module(source);
        let analysis = &module.bindings;
        let param = analysis
            .declarations
            .iter()
            .find(|d| d.name == "x" && d.kind == fan_hir::BindingKind::Parameter)
            .unwrap();
        let write = analysis
            .references
            .iter()
            .find(|r| {
                r.name == "y"
                    && matches!(
                        r.resolution,
                        Resolution::Resolved {
                            access: Access::Write,
                            ..
                        }
                    )
            })
            .unwrap()
            .id;
        let binding = param.binding.unwrap();
        module.functions[0].params = vec![MirParam {
            name: "x".to_string(),
            type_name: "整数".to_string(),
            variadic: false,
            binding,
            value: value_id(0),
            pos: POS,
        }];
        assert_eq!(module.functions[0].pos, POS);
        assert_eq!(module.functions[0].params[0].pos, POS);
        assert_eq!(module.functions[0].params[0].type_name, "整数");
        module.functions[0].blocks[0].instructions = vec![
            constant(1, 1),
            instruction(
                None,
                MirInstructionKind::Store {
                    reference: write,
                    value: value_id(1),
                },
            ),
            constant(2, 2),
            instruction(
                None,
                MirInstructionKind::Store {
                    reference: write,
                    value: value_id(2),
                },
            ),
        ];
        validate_module(&module).unwrap();
    }

    #[test]
    fn 只有末尾参数允许variadic() {
        let mut module = analyzed_module("定义 函数 f(任意 x)\n返回 x\n结束\n");
        let binding = module
            .bindings
            .declarations
            .iter()
            .find(|declaration| {
                declaration.name == "x" && declaration.kind == BindingKind::Parameter
            })
            .unwrap()
            .binding
            .unwrap();
        module.functions[0].params = vec![MirParam {
            name: "x".to_string(),
            type_name: String::new(),
            variadic: true,
            binding,
            value: value_id(0),
            pos: POS,
        }];
        validate_module(&module).unwrap();

        let second = module.functions[0].params[0].clone();
        module.functions[0].params.push(second);
        assert_invalid(&module, "只有最后一个参数可以设置 variadic");
    }

    #[test]
    fn 根绑定与跨函数捕获只保存引用而不分配upvalue() {
        let source = "变量 基数 = 7\n定义 函数 f()\n变量 局部 = 1\n变量 g = () => 局部 加 基数\n返回 g\n结束\n";
        let mut module = analyzed_module(source);
        let references = &module.bindings.references;
        let root = references
            .iter()
            .find(|reference| {
                reference.name == "基数"
                    && matches!(
                        reference.resolution,
                        Resolution::Resolved { captured: true, .. }
                    )
            })
            .unwrap();
        let Resolution::Resolved { binding, .. } = root.resolution else {
            unreachable!()
        };
        assert!(module.bindings.binding(binding).unwrap().root);
        let captured = references
            .iter()
            .find(|reference| {
                reference.name == "局部"
                    && matches!(
                        reference.resolution,
                        Resolution::Resolved { captured: true, .. }
                    )
            })
            .unwrap()
            .id;
        module.functions[0].blocks[0].instructions = vec![
            instruction(
                Some(value_id(0)),
                MirInstructionKind::Load { reference: root.id },
            ),
            instruction(
                Some(value_id(1)),
                MirInstructionKind::Load {
                    reference: captured,
                },
            ),
        ];
        validate_module(&module).unwrap();
    }

    #[test]
    fn declare校验声明绑定结果和初值() {
        let source = "定义 函数 f(任意 x)\n变量 y = x\n返回 y\n结束\n";
        let mut module = analyzed_module(source);
        let declaration = module
            .bindings
            .declarations
            .iter()
            .find(|declaration| declaration.name == "y")
            .unwrap()
            .id;
        let binding = module
            .bindings
            .declaration(declaration)
            .unwrap()
            .binding
            .unwrap();
        let declare = |result, value, declaration, binding| MirInstruction {
            result,
            kind: MirInstructionKind::Declare {
                declaration,
                binding,
                value,
            },
            pos: POS,
        };
        module.functions[0].blocks[0].instructions = vec![
            constant(0, 1),
            declare(None, value_id(0), declaration, binding),
        ];
        validate_module(&module).unwrap();

        let mut invalid = module.clone();
        invalid.functions[0].blocks[0].instructions[1] = declare(
            None,
            value_id(0),
            fan_hir::DeclarationId {
                module: MODULE,
                index: 999,
            },
            binding,
        );
        assert_invalid(&invalid, "声明");

        let mut wrong_binding = module.clone();
        let other_binding = module
            .bindings
            .declarations
            .iter()
            .find(|candidate| candidate.name == "x")
            .unwrap()
            .binding
            .unwrap();
        wrong_binding.functions[0].blocks[0].instructions[1] =
            declare(None, value_id(0), declaration, other_binding);
        assert_invalid(&wrong_binding, "未指向绑定");

        let mut with_result = module.clone();
        with_result.functions[0].blocks[0].instructions[1] =
            declare(Some(value_id(1)), value_id(0), declaration, binding);
        assert_invalid(&with_result, "不得产生结果");

        let mut undefined_initial = module;
        undefined_initial.functions[0].blocks[0].instructions[1] =
            declare(None, value_id(8), declaration, binding);
        assert_invalid(&undefined_initial, "未定义的值");
    }

    #[test]
    fn 未链接的全局导入native特殊和动态引用均可通过() {
        let source = "\
导入 \"工具\" 作为 工具
定义 原生(\"print\") 函数 打印(任意 x)
返回 空
结束
定义 函数 f(任意 对象)
恢复()
打印(1)
未知()
对象.读取()
返回 工具.答案
结束
";
        let mut module = analyzed_module(source);
        let references = &module.bindings.references;
        let pick = |predicate: fn(&Resolution) -> bool| {
            references
                .iter()
                .find(|r| predicate(&r.resolution))
                .unwrap_or_else(|| panic!("缺少预期引用：{references:#?}"))
                .id
        };
        let refs = [
            pick(|r| matches!(r, Resolution::RuntimeFallback { .. })),
            pick(|r| matches!(r, Resolution::ImportedMember { .. })),
            pick(|r| matches!(r, Resolution::NativeAlias { .. })),
            pick(|r| matches!(r, Resolution::SpecialCall { .. })),
            pick(|r| matches!(r, Resolution::DynamicMember { .. })),
        ];
        module.functions[0].blocks[0].instructions = refs
            .into_iter()
            .enumerate()
            .map(|(index, reference)| {
                instruction(
                    Some(value_id(index as u32)),
                    MirInstructionKind::Load { reference },
                )
            })
            .collect();
        validate_module(&module).unwrap();
    }

    #[test]
    fn 损坏的模块函数和参数身份明确报错() {
        let mut module = module_with(vec![function_with(vec![return_block(0, Vec::new())])]);
        module.module = AnalysisModuleId(8);
        assert_invalid(&module, "绑定分析模块");

        let mut module = module_with(vec![function_with(vec![return_block(0, Vec::new())])]);
        module.functions.push(module.functions[0].clone());
        assert_invalid(&module, "重复函数 ID");

        let mut module = module_with(vec![function_with(vec![return_block(0, Vec::new())])]);
        module.functions[0].params.push(MirParam {
            name: "x".to_string(),
            type_name: String::new(),
            variadic: false,
            binding: BindingId {
                module: MODULE,
                index: 999,
            },
            value: value_id(0),
            pos: POS,
        });
        assert_invalid(&module, "参数绑定");
    }

    #[test]
    fn 函数声明和直接call目标的局部一致性被验证() {
        let source = "\
定义 函数 f(任意 x)
返回 g(x)
结束
定义 函数 g(任意 x)
返回 x
结束
";
        let mut base = analyzed_module(source);
        let reference = base
            .bindings
            .references
            .iter()
            .find(|reference| {
                reference.name == "g"
                    && matches!(
                        reference.resolution,
                        Resolution::Resolved {
                            access: Access::Call,
                            ..
                        }
                    )
            })
            .unwrap()
            .id;
        let g_declaration = base
            .bindings
            .declarations
            .iter()
            .find(|declaration| {
                declaration.name == "g" && declaration.kind == BindingKind::RootFunction
            })
            .unwrap()
            .id;
        base.functions[0].blocks[0].instructions = vec![
            constant(0, 7),
            instruction(
                Some(value_id(1)),
                MirInstructionKind::Call {
                    reference,
                    target: Some(g_declaration),
                    args: vec![crate::MirCallArg {
                        value: value_id(0),
                        spread: true,
                    }],
                },
            ),
        ];
        base.functions[0].blocks[0].terminator = Some(MirTerminator::Return {
            values: vec![value_id(1)],
            pos: POS,
        });
        validate_module(&base).unwrap();

        let mut undefined_spread = base.clone();
        let MirInstructionKind::Call { args, .. } =
            &mut undefined_spread.functions[0].blocks[0].instructions[1].kind
        else {
            unreachable!()
        };
        args[0].value = value_id(99);
        assert_invalid(&undefined_spread, "未定义的值");

        let mut wrong_binding = base.clone();
        let f_declaration = wrong_binding.functions[0].declaration;
        let MirInstructionKind::Call { target, .. } =
            &mut wrong_binding.functions[0].blocks[0].instructions[1].kind
        else {
            unreachable!()
        };
        *target = Some(f_declaration);
        assert_invalid(&wrong_binding, "与引用绑定");

        let mut missing_target = base.clone();
        let MirInstructionKind::Call { target, .. } =
            &mut missing_target.functions[0].blocks[0].instructions[1].kind
        else {
            unreachable!()
        };
        target.as_mut().unwrap().index = 999;
        assert_invalid(&missing_target, "Call target");
        assert_invalid(&missing_target, "不存在");

        let mut cross_module = base.clone();
        let MirInstructionKind::Call { target, .. } =
            &mut cross_module.functions[0].blocks[0].instructions[1].kind
        else {
            unreachable!()
        };
        target.as_mut().unwrap().module = AnalysisModuleId(99);
        assert_invalid(&cross_module, "不属于模块");

        let mut non_function = base.clone();
        let parameter = non_function
            .bindings
            .declarations
            .iter()
            .find(|declaration| declaration.kind == BindingKind::Parameter)
            .unwrap()
            .id;
        let MirInstructionKind::Call { target, .. } =
            &mut non_function.functions[0].blocks[0].instructions[1].kind
        else {
            unreachable!()
        };
        *target = Some(parameter);
        assert_invalid(&non_function, "不是 RootFunction");

        let mut missing_function_declaration = base.clone();
        missing_function_declaration.functions[0].declaration.index = 999;
        assert_invalid(&missing_function_declaration, "函数声明");
        assert_invalid(&missing_function_declaration, "不存在");

        let mut wrong_function_name = base.clone();
        wrong_function_name.functions[0].declaration = g_declaration;
        assert_invalid(&wrong_function_name, "RootFunction");

        let mut duplicate_declaration = base;
        let mut second = duplicate_declaration.functions[0].clone();
        second.id.index = 1;
        duplicate_declaration.functions.push(second);
        assert_invalid(&duplicate_declaration, "复用声明");
    }

    #[test]
    fn 损坏的块边和终止符明确报错() {
        let empty = function_with(Vec::new());
        assert_invalid(&module_with(vec![empty]), "没有入口基本块");

        let duplicate = function_with(vec![
            return_block(0, Vec::new()),
            return_block(0, Vec::new()),
        ]);
        assert_invalid(&module_with(vec![duplicate]), "重复基本块 ID");

        let bad_target = function_with(vec![block(
            0,
            Vec::new(),
            Some(MirTerminator::Jump {
                target: block_id(1),
                pos: POS,
            }),
        )]);
        assert_invalid(&module_with(vec![bad_target]), "跳转目标");

        let mut cross = block_id(1);
        cross.function = 9;
        let bad_cross_target = function_with(vec![block(
            0,
            Vec::new(),
            Some(MirTerminator::Jump {
                target: cross,
                pos: POS,
            }),
        )]);
        assert_invalid(&module_with(vec![bad_cross_target]), "不属于函数");

        let missing = function_with(vec![block(0, Vec::new(), None)]);
        assert_invalid(&module_with(vec![missing]), "缺少终止符");

        let bad_return = function_with(vec![return_block(0, vec![value_id(9)])]);
        assert_invalid(&module_with(vec![bad_return]), "未定义的值");
    }

    #[test]
    fn 损坏的值定义使用和指令结果明确报错() {
        let duplicate = function_with(vec![block(
            0,
            vec![constant(0, 1), constant(0, 2)],
            Some(MirTerminator::Return {
                values: vec![value_id(0)],
                pos: POS,
            }),
        )]);
        assert_invalid(&module_with(vec![duplicate]), "重复定义");

        let mut cross_value = value_id(0);
        cross_value.function = 4;
        let foreign = function_with(vec![block(
            0,
            vec![instruction(
                Some(cross_value),
                MirInstructionKind::Constant(MirConstant::Nil),
            )],
            Some(MirTerminator::Return {
                values: vec![cross_value],
                pos: POS,
            }),
        )]);
        assert_invalid(&module_with(vec![foreign]), "不属于函数");

        let missing_result = function_with(vec![block(
            0,
            vec![instruction(
                None,
                MirInstructionKind::Constant(MirConstant::Nil),
            )],
            Some(MirTerminator::Return {
                values: Vec::new(),
                pos: POS,
            }),
        )]);
        assert_invalid(&module_with(vec![missing_result]), "必须有结果");

        let store_with_result = function_with(vec![block(
            0,
            vec![instruction(
                Some(value_id(0)),
                MirInstructionKind::Store {
                    reference: ReferenceId {
                        module: MODULE,
                        index: 999,
                    },
                    value: value_id(0),
                },
            )],
            Some(MirTerminator::Return {
                values: Vec::new(),
                pos: POS,
            }),
        )]);
        assert_invalid(&module_with(vec![store_with_result]), "不得产生结果");
    }

    #[test]
    fn phi检查真实前驱重复来源输入值和结果形态() {
        let phi_function = |inputs: Vec<MirPhiArg>, result: Option<MirValueId>| {
            function_with(vec![
                block(
                    0,
                    vec![constant(0, 1)],
                    Some(MirTerminator::Branch {
                        condition: value_id(0),
                        then_block: block_id(1),
                        else_block: block_id(2),
                        pos: POS,
                    }),
                ),
                block(
                    1,
                    vec![constant(1, 2)],
                    Some(MirTerminator::Jump {
                        target: block_id(3),
                        pos: POS,
                    }),
                ),
                block(
                    2,
                    vec![constant(2, 3)],
                    Some(MirTerminator::Jump {
                        target: block_id(3),
                        pos: POS,
                    }),
                ),
                block(
                    3,
                    vec![instruction(result, MirInstructionKind::Phi { inputs })],
                    Some(MirTerminator::Return {
                        values: result.into_iter().collect(),
                        pos: POS,
                    }),
                ),
            ])
        };
        let input = |block, value| MirPhiArg {
            block: block_id(block),
            value: value_id(value),
        };
        let valid_inputs = vec![input(1, 1), input(2, 2)];
        validate_module(&module_with(vec![phi_function(
            valid_inputs.clone(),
            Some(value_id(4)),
        )]))
        .unwrap();

        let non_predecessor = vec![input(0, 0), input(2, 2)];
        assert_invalid(
            &module_with(vec![phi_function(non_predecessor, Some(value_id(4)))]),
            "没有直接到达当前块",
        );

        let duplicate_source = vec![input(1, 1), input(1, 2)];
        assert_invalid(
            &module_with(vec![phi_function(duplicate_source, Some(value_id(4)))]),
            "重复",
        );

        let undefined_value = vec![input(1, 8), input(2, 2)];
        assert_invalid(
            &module_with(vec![phi_function(undefined_value, Some(value_id(4)))]),
            "未定义的值",
        );

        let mut foreign = input(1, 1);
        foreign.block.function = 9;
        assert_invalid(
            &module_with(vec![phi_function(
                vec![foreign, input(2, 2)],
                Some(value_id(4)),
            )]),
            "不属于函数",
        );

        assert_invalid(
            &module_with(vec![phi_function(valid_inputs, None)]),
            "必须有结果",
        );
    }

    #[test]
    fn 数组长度和下标指令检查全部操作数与结果形态() {
        let values = vec![constant(0, 10), constant(1, 1), constant(2, 20)];
        let valid = vec![
            instruction(
                Some(value_id(3)),
                MirInstructionKind::ArrayLiteral {
                    elements: vec![value_id(0), value_id(2)],
                },
            ),
            instruction(
                Some(value_id(7)),
                MirInstructionKind::ArrayConcat {
                    left: value_id(3),
                    right: value_id(3),
                },
            ),
            instruction(
                Some(value_id(8)),
                MirInstructionKind::DictMerge {
                    left: value_id(3),
                    right: value_id(3),
                },
            ),
            instruction(
                Some(value_id(5)),
                MirInstructionKind::ArrayLen {
                    target: value_id(3),
                },
            ),
            instruction(
                Some(value_id(10)),
                MirInstructionKind::ArraySlice {
                    target: value_id(3),
                    low: Some(value_id(1)),
                    high: None,
                },
            ),
            instruction(
                Some(value_id(6)),
                MirInstructionKind::IterGet {
                    target: value_id(3),
                    index: value_id(1),
                    role: crate::MirIterRole::FirstValue,
                },
            ),
            instruction(
                Some(value_id(4)),
                MirInstructionKind::IndexGet {
                    target: value_id(3),
                    index: value_id(1),
                },
            ),
            instruction(
                None,
                MirInstructionKind::IndexSet {
                    target: value_id(3),
                    index: value_id(1),
                    value: value_id(2),
                },
            ),
            instruction(
                None,
                MirInstructionKind::TupleCheckLen {
                    target: value_id(3),
                    expected: 2,
                },
            ),
            instruction(
                Some(value_id(9)),
                MirInstructionKind::TupleGet {
                    target: value_id(3),
                    index: 1,
                },
            ),
        ];
        let mut body = values;
        body.extend(valid);
        let module = module_with(vec![function_with(vec![block(
            0,
            body,
            Some(MirTerminator::Return {
                values: vec![value_id(4)],
                pos: POS,
            }),
        )])]);
        validate_module(&module).unwrap();

        let bad_operands = [
            MirInstructionKind::ArrayLiteral {
                elements: vec![value_id(99)],
            },
            MirInstructionKind::ArrayConcat {
                left: value_id(99),
                right: value_id(1),
            },
            MirInstructionKind::ArrayConcat {
                left: value_id(0),
                right: value_id(99),
            },
            MirInstructionKind::DictMerge {
                left: value_id(99),
                right: value_id(1),
            },
            MirInstructionKind::DictMerge {
                left: value_id(0),
                right: value_id(99),
            },
            MirInstructionKind::ArrayLen {
                target: value_id(99),
            },
            MirInstructionKind::ArraySlice {
                target: value_id(99),
                low: Some(value_id(1)),
                high: Some(value_id(2)),
            },
            MirInstructionKind::ArraySlice {
                target: value_id(0),
                low: Some(value_id(99)),
                high: None,
            },
            MirInstructionKind::ArraySlice {
                target: value_id(0),
                low: None,
                high: Some(value_id(99)),
            },
            MirInstructionKind::IterGet {
                target: value_id(99),
                index: value_id(1),
                role: crate::MirIterRole::FirstKey,
            },
            MirInstructionKind::IterGet {
                target: value_id(0),
                index: value_id(99),
                role: crate::MirIterRole::Second,
            },
            MirInstructionKind::IndexGet {
                target: value_id(99),
                index: value_id(1),
            },
            MirInstructionKind::IndexGet {
                target: value_id(0),
                index: value_id(99),
            },
            MirInstructionKind::IndexSet {
                target: value_id(99),
                index: value_id(1),
                value: value_id(2),
            },
            MirInstructionKind::IndexSet {
                target: value_id(0),
                index: value_id(99),
                value: value_id(2),
            },
            MirInstructionKind::IndexSet {
                target: value_id(0),
                index: value_id(1),
                value: value_id(99),
            },
            MirInstructionKind::TupleCheckLen {
                target: value_id(99),
                expected: 2,
            },
            MirInstructionKind::TupleGet {
                target: value_id(99),
                index: 0,
            },
        ];
        for kind in bad_operands {
            let mut body = vec![constant(0, 10), constant(1, 1), constant(2, 20)];
            let result = if matches!(
                kind,
                MirInstructionKind::IndexSet { .. } | MirInstructionKind::TupleCheckLen { .. }
            ) {
                None
            } else {
                Some(value_id(3))
            };
            body.push(instruction(result, kind));
            let module = module_with(vec![function_with(vec![block(
                0,
                body,
                Some(MirTerminator::Return {
                    values: vec![value_id(0)],
                    pos: POS,
                }),
            )])]);
            assert_invalid(&module, "未定义");
        }

        let wrong_shapes = [
            instruction(None, MirInstructionKind::ArrayLiteral { elements: vec![] }),
            instruction(
                None,
                MirInstructionKind::ArrayConcat {
                    left: value_id(0),
                    right: value_id(1),
                },
            ),
            instruction(
                None,
                MirInstructionKind::DictMerge {
                    left: value_id(0),
                    right: value_id(1),
                },
            ),
            instruction(
                None,
                MirInstructionKind::ArrayLen {
                    target: value_id(0),
                },
            ),
            instruction(
                None,
                MirInstructionKind::ArraySlice {
                    target: value_id(0),
                    low: None,
                    high: None,
                },
            ),
            instruction(
                None,
                MirInstructionKind::IterGet {
                    target: value_id(0),
                    index: value_id(1),
                    role: crate::MirIterRole::FirstValue,
                },
            ),
            instruction(
                None,
                MirInstructionKind::IndexGet {
                    target: value_id(0),
                    index: value_id(1),
                },
            ),
            instruction(
                Some(value_id(3)),
                MirInstructionKind::IndexSet {
                    target: value_id(0),
                    index: value_id(1),
                    value: value_id(2),
                },
            ),
            instruction(
                Some(value_id(3)),
                MirInstructionKind::TupleCheckLen {
                    target: value_id(0),
                    expected: 2,
                },
            ),
            instruction(
                None,
                MirInstructionKind::TupleGet {
                    target: value_id(0),
                    index: 0,
                },
            ),
        ];
        for instruction in wrong_shapes {
            let module = module_with(vec![function_with(vec![block(
                0,
                vec![
                    constant(0, 10),
                    constant(1, 1),
                    constant(2, 20),
                    instruction,
                ],
                Some(MirTerminator::Return {
                    values: vec![value_id(0)],
                    pos: POS,
                }),
            )])]);
            assert_invalid(&module, "结果 ValueId");
        }

        let foreign = MirValueId {
            module: MODULE,
            function: 1,
            index: 0,
        };
        for kind in [
            MirInstructionKind::TupleCheckLen {
                target: foreign,
                expected: 2,
            },
            MirInstructionKind::TupleGet {
                target: foreign,
                index: 0,
            },
        ] {
            let module = module_with(vec![function_with(vec![block(
                0,
                vec![instruction(
                    if matches!(kind, MirInstructionKind::TupleCheckLen { .. }) {
                        None
                    } else {
                        Some(value_id(3))
                    },
                    kind,
                )],
                Some(MirTerminator::Return {
                    values: vec![value_id(0)],
                    pos: POS,
                }),
            )])]);
            assert_invalid(&module, "不属于函数");
        }

        let duplicate_get = instruction(
            Some(value_id(0)),
            MirInstructionKind::TupleGet {
                target: value_id(0),
                index: 0,
            },
        );
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![constant(0, 10), duplicate_get],
            Some(MirTerminator::Return {
                values: vec![value_id(0)],
                pos: POS,
            }),
        )])]);
        assert_invalid(&module, "重复定义");
    }

    #[test]
    fn stringify检查操作数和唯一结果() {
        let valid = instruction(
            Some(value_id(3)),
            MirInstructionKind::Stringify {
                operand: value_id(0),
            },
        );
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![constant(0, 10), valid],
            Some(MirTerminator::Return {
                values: vec![value_id(3)],
                pos: POS,
            }),
        )])]);
        validate_module(&module).unwrap();

        for (result, operand, fragment) in [
            (Some(value_id(3)), value_id(99), "未定义的值"),
            (None, value_id(0), "必须有结果"),
            (Some(value_id(0)), value_id(0), "重复定义"),
        ] {
            let module = module_with(vec![function_with(vec![block(
                0,
                vec![
                    constant(0, 10),
                    instruction(result, MirInstructionKind::Stringify { operand }),
                ],
                Some(MirTerminator::Return {
                    values: vec![value_id(0)],
                    pos: POS,
                }),
            )])]);
            assert_invalid(&module, fragment);
        }

        let foreign = MirValueId {
            module: MODULE,
            function: 1,
            index: 0,
        };
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![instruction(
                Some(value_id(3)),
                MirInstructionKind::Stringify { operand: foreign },
            )],
            Some(MirTerminator::Return {
                values: vec![value_id(0)],
                pos: POS,
            }),
        )])]);
        assert_invalid(&module, "不属于函数");
    }

    #[test]
    fn type_test检查operand和唯一结果() {
        let kind = MirInstructionKind::TypeTest {
            operand: value_id(0),
            target: crate::MirPrimitiveType::Array,
        };
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![
                constant(0, 10),
                instruction(Some(value_id(3)), kind.clone()),
            ],
            Some(MirTerminator::Return {
                values: vec![value_id(3)],
                pos: POS,
            }),
        )])]);
        validate_module(&module).unwrap();

        for (result, operand, fragment) in [
            (Some(value_id(3)), value_id(99), "未定义的值"),
            (None, value_id(0), "必须有结果"),
            (Some(value_id(0)), value_id(0), "重复定义"),
        ] {
            let MirInstructionKind::TypeTest { target, .. } = kind else {
                unreachable!()
            };
            let module = module_with(vec![function_with(vec![block(
                0,
                vec![
                    constant(0, 10),
                    instruction(result, MirInstructionKind::TypeTest { operand, target }),
                ],
                Some(MirTerminator::Return {
                    values: vec![value_id(0)],
                    pos: POS,
                }),
            )])]);
            assert_invalid(&module, fragment);
        }

        let foreign = MirValueId {
            module: MODULE,
            function: 1,
            index: 0,
        };
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![instruction(
                Some(value_id(3)),
                MirInstructionKind::TypeTest {
                    operand: foreign,
                    target: crate::MirPrimitiveType::Integer,
                },
            )],
            Some(MirTerminator::Return {
                values: vec![value_id(0)],
                pos: POS,
            }),
        )])]);
        assert_invalid(&module, "不属于函数");
    }

    #[test]
    fn type_cast检查operand和唯一tuple结果() {
        let target = crate::MirPrimitiveType::Integer;
        let cast =
            |result, operand| instruction(result, MirInstructionKind::TypeCast { operand, target });
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![constant(0, 10), cast(Some(value_id(3)), value_id(0))],
            Some(MirTerminator::Return {
                values: vec![value_id(3)],
                pos: POS,
            }),
        )])]);
        validate_module(&module).unwrap();

        for (result, operand, fragment) in [
            (Some(value_id(3)), value_id(99), "未定义的值"),
            (None, value_id(0), "必须有结果"),
            (Some(value_id(0)), value_id(0), "重复定义"),
        ] {
            let module = module_with(vec![function_with(vec![block(
                0,
                vec![constant(0, 10), cast(result, operand)],
                Some(MirTerminator::Return {
                    values: vec![value_id(0)],
                    pos: POS,
                }),
            )])]);
            assert_invalid(&module, fragment);
        }

        let foreign = MirValueId {
            module: MODULE,
            function: 1,
            index: 0,
        };
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![cast(Some(value_id(3)), foreign)],
            Some(MirTerminator::Return {
                values: vec![value_id(0)],
                pos: POS,
            }),
        )])]);
        assert_invalid(&module, "不属于函数");
    }

    #[test]
    fn 字典字面量检查每个键值和结果形态() {
        let valid = instruction(
            Some(value_id(3)),
            MirInstructionKind::DictLiteral {
                entries: vec![
                    MirDictEntry {
                        key: value_id(0),
                        value: value_id(2),
                    },
                    MirDictEntry {
                        key: value_id(1),
                        value: value_id(0),
                    },
                ],
            },
        );
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![constant(0, 10), constant(1, 1), constant(2, 20), valid],
            Some(MirTerminator::Return {
                values: vec![value_id(3)],
                pos: POS,
            }),
        )])]);
        validate_module(&module).unwrap();

        let empty = instruction(
            Some(value_id(3)),
            MirInstructionKind::DictLiteral { entries: vec![] },
        );
        let module = module_with(vec![function_with(vec![block(
            0,
            vec![constant(0, 10), empty],
            Some(MirTerminator::Return {
                values: vec![value_id(3)],
                pos: POS,
            }),
        )])]);
        validate_module(&module).unwrap();

        for entries in [
            vec![MirDictEntry {
                key: value_id(99),
                value: value_id(2),
            }],
            vec![MirDictEntry {
                key: value_id(0),
                value: value_id(99),
            }],
            vec![
                MirDictEntry {
                    key: value_id(0),
                    value: value_id(1),
                },
                MirDictEntry {
                    key: value_id(99),
                    value: value_id(2),
                },
            ],
        ] {
            let module = module_with(vec![function_with(vec![block(
                0,
                vec![
                    constant(0, 10),
                    constant(1, 1),
                    constant(2, 20),
                    instruction(
                        Some(value_id(3)),
                        MirInstructionKind::DictLiteral { entries },
                    ),
                ],
                Some(MirTerminator::Return {
                    values: vec![value_id(0)],
                    pos: POS,
                }),
            )])]);
            assert_invalid(&module, "未定义");
        }

        {
            let result = None;
            let module = module_with(vec![function_with(vec![block(
                0,
                vec![
                    constant(0, 10),
                    constant(1, 1),
                    constant(2, 20),
                    instruction(
                        result,
                        MirInstructionKind::DictLiteral {
                            entries: vec![MirDictEntry {
                                key: value_id(0),
                                value: value_id(1),
                            }],
                        },
                    ),
                ],
                Some(MirTerminator::Return {
                    values: vec![value_id(0)],
                    pos: POS,
                }),
            )])]);
            assert_invalid(&module, "结果 ValueId");
        }
    }

    #[test]
    fn 缺失引用与无效操作数不会panic() {
        let missing_reference = function_with(vec![block(
            0,
            vec![instruction(
                Some(value_id(0)),
                MirInstructionKind::Load {
                    reference: ReferenceId {
                        module: MODULE,
                        index: 999,
                    },
                },
            )],
            Some(MirTerminator::Return {
                values: vec![value_id(0)],
                pos: POS,
            }),
        )]);
        assert_invalid(&module_with(vec![missing_reference]), "名字引用");

        let undefined_operand = function_with(vec![block(
            0,
            vec![instruction(
                Some(value_id(0)),
                MirInstructionKind::Unary {
                    op: "负".to_string(),
                    operand: value_id(8),
                },
            )],
            Some(MirTerminator::Return {
                values: vec![value_id(0)],
                pos: POS,
            }),
        )]);
        assert_invalid(&module_with(vec![undefined_operand]), "未定义的值");
    }
}
