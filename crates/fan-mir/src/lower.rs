//! 普通顶层函数的 HIR→MIR 降级。
//!
//! 这是窄口子集：支持直线语句、短路表达式、If 条件 CFG、While/Repeat/Times、
//! Break/Continue、Switch、局部读改写、无 Spread 数组/字典与下标读写、受限数组/字符串/字典 ForEach、不可重写的同模块根函数直接调用，
//! 以及身份已验证的显式 NativeAlias 调用；不处理一般动态/外部调用、自定义迭代器、字典 Spread、对象、闭包、
//! Defer、Spawn 或完整类型检查（仅支持八种基本 TypeTest）。
//! 未支持构造显式报错，绝不以 Nil、跳过语句或猜测名字身份的方式生成 MIR。

use std::fmt;

use fan_ast::Position;
use fan_hir::{
    Access, BindingAnalysis, BindingId, BindingKind, DeclarationId, HirBranch, HirExpr,
    HirFunction, HirProgram, HirStmt, HirSwitchKind, NameReference, Resolution,
};

use crate::model::{
    MirBlock, MirBlockId, MirCallArg, MirConstant, MirDictEntry, MirFunction, MirFunctionId,
    MirInstruction, MirInstructionKind, MirIterRole, MirParam, MirPhiArg, MirPrimitiveType,
    MirTerminator, MirValueId,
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

/// 将一个普通顶层函数及其受支持语句降为 MIR；函数 ID 由调用方分配。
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
    if let Some(param) = function
        .params
        .iter()
        .find(|param| !param.type_name.is_empty() && !is_supported_signature_type(&param.type_name))
    {
        return reject(&format!(
            "参数类型尚未纳入 MIR 基本运行时检查白名单：{}",
            param.type_name
        ));
    }
    if function.params.iter().any(|param| param.default.is_some()) {
        return reject("默认参数尚未支持");
    }
    if function
        .params
        .iter()
        .enumerate()
        .any(|(index, param)| param.variadic && index + 1 != function.params.len())
    {
        return reject("只有最后一个参数可以是可变参数");
    }
    if let Some(return_type) = function
        .return_types
        .iter()
        .find(|return_type| !is_supported_signature_type(return_type))
    {
        return reject(&format!(
            "返回类型尚未纳入 MIR 基本运行时检查白名单：{return_type}"
        ));
    }
    if function.native.is_some() {
        return reject("native 函数尚未支持");
    }
    if function.mixfix.is_some() {
        return reject("分段函数尚未支持");
    }

    let mut lower = FunctionLowering {
        program,
        analysis,
        function,
        function_index,
        function_id,
        next_value: 0,
        next_block: 1,
        current_block: 0,
        loops: Vec::new(),
        blocks: vec![MirBlock {
            id: MirBlockId {
                module: function_id.module,
                function: function_id.index,
                index: 0,
            },
            instructions: Vec::new(),
            terminator: None,
        }],
    };
    let mir_function = lower.run()?;
    if !mir_function.return_types.is_empty() {
        let expected = mir_function.return_types.len();
        for block in &mir_function.blocks {
            if let Some(MirTerminator::Return { values, pos }) = &block.terminator {
                if values.len() != expected {
                    return Err(MirLowerError::new(
                        *pos,
                        format!(
                            "返回类型契约要求每个 Return 恰好提供 {expected} 个值，实际为 {} 个",
                            values.len()
                        ),
                    )
                    .in_function(function, function_index));
                }
            }
        }
    }
    Ok(mir_function)
}

#[derive(Debug, Clone, Copy)]
enum RmwAddress {
    Local(fan_hir::ReferenceId),
    Index {
        target: MirValueId,
        index: MirValueId,
    },
}

struct FunctionLowering<'a> {
    program: &'a HirProgram,
    analysis: &'a BindingAnalysis,
    function: &'a HirFunction,
    function_index: usize,
    function_id: MirFunctionId,
    next_value: u32,
    next_block: u32,
    current_block: usize,
    loops: Vec<LoopTargets>,
    blocks: Vec<MirBlock>,
}

struct LoopTargets {
    continue_target: MirBlockId,
    break_target: MirBlockId,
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
        self.blocks[self.current_block]
            .instructions
            .push(MirInstruction {
                result: Some(value),
                kind,
                pos,
            });
        value
    }

    fn emit_void(&mut self, kind: MirInstructionKind, pos: Position) {
        self.blocks[self.current_block]
            .instructions
            .push(MirInstruction {
                result: None,
                kind,
                pos,
            });
    }

    fn run(&mut self) -> MirLowerResult<MirFunction> {
        let declaration = self.find_declaration(
            &self.function.name,
            self.function.pos,
            BindingKind::RootFunction,
        )?;
        let declaration_id = declaration.id;
        self.declaration_binding(declaration_id, &self.function.name, self.function.pos)?;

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

        for stmt in &self.function.body {
            self.lower_stmt(stmt)?;
        }

        if !self.current_block_terminated() {
            let pos = self.function.pos;
            let nil = self.emit_result(MirInstructionKind::Constant(MirConstant::Nil), pos);
            self.terminate_return(vec![nil], pos);
        }

        Ok(MirFunction {
            id: self.function_id,
            declaration: declaration_id,
            name: self.function.name.clone(),
            visibility: self.function.visibility,
            params,
            return_types: self.function.return_types.clone(),
            tags: self.function.tags.clone(),
            pos: self.function.pos,
            blocks: std::mem::take(&mut self.blocks),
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
        self.blocks[self.current_block].terminator = Some(MirTerminator::Return { values, pos });
    }

    fn create_block(&mut self) -> MirBlockId {
        let index = self.next_block;
        self.next_block = self.next_block.checked_add(1).expect("BlockId 序号溢出");
        let id = self.block_id(index);
        self.blocks.push(MirBlock {
            id,
            instructions: Vec::new(),
            terminator: None,
        });
        id
    }

    fn switch_to(&mut self, id: MirBlockId) {
        self.current_block = self
            .blocks
            .iter()
            .position(|block| block.id == id)
            .expect("刚创建的块应存在");
    }

    fn terminate_jump(&mut self, target: MirBlockId, pos: Position) {
        self.blocks[self.current_block].terminator = Some(MirTerminator::Jump { target, pos });
    }

    fn current_block_terminated(&self) -> bool {
        self.blocks[self.current_block].terminator.is_some()
    }

    fn terminate_jump_if_open(&mut self, target: MirBlockId, pos: Position) {
        if !self.current_block_terminated() {
            self.terminate_jump(target, pos);
        }
    }

    fn lower_return(&mut self, values: &[HirExpr], pos: Position) -> MirLowerResult<()> {
        if values.is_empty() {
            let nil = self.emit_result(MirInstructionKind::Constant(MirConstant::Nil), pos);
            self.terminate_return(vec![nil], pos);
            return Ok(());
        }
        let values = values
            .iter()
            .map(|value| self.lower_expr(value))
            .collect::<MirLowerResult<Vec<_>>>()?;
        self.terminate_return(values, pos);
        Ok(())
    }

    fn lower_short_circuit(
        &mut self,
        op: &str,
        left_expr: &HirExpr,
        right_expr: &HirExpr,
        pos: Position,
    ) -> MirLowerResult<MirValueId> {
        let left = self.lower_expr(left_expr)?;

        let right_block = self.create_block();
        let short_block = self.create_block();
        let merge_block = self.create_block();

        let (then_block, else_block) = if matches!(op, "且" | "&&") {
            (right_block, short_block)
        } else {
            (short_block, right_block)
        };
        self.blocks[self.current_block].terminator = Some(MirTerminator::Branch {
            condition: left,
            then_block,
            else_block,
            pos,
        });

        self.switch_to(right_block);
        let right = self.lower_expr(right_expr)?;
        let right_end = self.blocks[self.current_block].id;
        self.terminate_jump(merge_block, pos);

        self.switch_to(short_block);
        self.terminate_jump(merge_block, pos);

        self.switch_to(merge_block);
        let result = self.value_id();
        self.blocks[self.current_block]
            .instructions
            .push(MirInstruction {
                result: Some(result),
                kind: MirInstructionKind::Phi {
                    inputs: vec![
                        MirPhiArg {
                            block: short_block,
                            value: left,
                        },
                        MirPhiArg {
                            block: right_end,
                            value: right,
                        },
                    ],
                },
                pos,
            });
        Ok(result)
    }

    fn lower_if(
        &mut self,
        branches: &[HirBranch],
        else_: Option<&[HirStmt]>,
        pos: Position,
    ) -> MirLowerResult<()> {
        if branches.is_empty() {
            return Err(self.error(pos, "If 至少需要一个条件分支"));
        }
        let merge = self.create_block();
        let branch_count = branches.len();

        for (index, branch) in branches.iter().enumerate() {
            let condition = self.lower_expr(&branch.condition)?;
            let body_block = self.create_block();
            let next_is_else_if = index + 1 < branch_count;
            let false_block = if next_is_else_if || else_.is_some() {
                self.create_block()
            } else {
                merge
            };
            self.blocks[self.current_block].terminator = Some(MirTerminator::Branch {
                condition,
                then_block: body_block,
                else_block: false_block,
                pos: branch.condition.pos(),
            });

            self.switch_to(body_block);
            self.lower_body(&branch.body)?;
            self.terminate_jump_if_open(merge, pos);

            if next_is_else_if {
                self.switch_to(false_block);
            } else if let Some(otherwise) = else_ {
                self.switch_to(false_block);
                self.lower_body(otherwise)?;
                self.terminate_jump_if_open(merge, pos);
            }
        }

        self.switch_to(merge);
        Ok(())
    }

    fn lower_while(
        &mut self,
        condition: &HirExpr,
        body: &[HirStmt],
        pos: Position,
    ) -> MirLowerResult<()> {
        let current = &self.blocks[self.current_block];
        let condition_start = if current.instructions.is_empty() && current.terminator.is_none() {
            current.id
        } else {
            let condition_start = self.create_block();
            self.terminate_jump(condition_start, condition.pos());
            self.switch_to(condition_start);
            condition_start
        };
        let condition_value = self.lower_expr(condition)?;
        let body_block = self.create_block();
        let exit_block = self.create_block();
        self.blocks[self.current_block].terminator = Some(MirTerminator::Branch {
            condition: condition_value,
            then_block: body_block,
            else_block: exit_block,
            pos: condition.pos(),
        });

        self.switch_to(body_block);
        self.loops.push(LoopTargets {
            continue_target: condition_start,
            break_target: exit_block,
        });
        let body_result = self.lower_body(body);
        self.loops.pop();
        body_result?;
        self.terminate_jump_if_open(condition_start, pos);

        self.switch_to(exit_block);
        Ok(())
    }

    fn lower_repeat(
        &mut self,
        body: &[HirStmt],
        until: &HirExpr,
        pos: Position,
    ) -> MirLowerResult<()> {
        let body_block = self.create_block();
        let condition_block = self.create_block();
        let exit_block = self.create_block();
        self.terminate_jump(body_block, pos);

        self.switch_to(body_block);
        self.loops.push(LoopTargets {
            continue_target: condition_block,
            break_target: exit_block,
        });
        let body_result = self.lower_body(body);
        self.loops.pop();
        body_result?;
        self.terminate_jump_if_open(condition_block, pos);

        self.switch_to(condition_block);
        let condition_value = self.lower_expr(until)?;
        self.blocks[self.current_block].terminator = Some(MirTerminator::Branch {
            condition: condition_value,
            then_block: exit_block,
            else_block: body_block,
            pos: until.pos(),
        });

        self.switch_to(exit_block);
        Ok(())
    }

    fn lower_times(
        &mut self,
        count: &HirExpr,
        body: &[HirStmt],
        pos: Position,
    ) -> MirLowerResult<()> {
        let initial_count = self.lower_expr(count)?;
        let count_end = self.blocks[self.current_block].id;

        let condition = self.create_block();
        let body_block = self.create_block();
        let decrement = self.create_block();
        let exit_block = self.create_block();
        self.terminate_jump(condition, count.pos());

        self.switch_to(condition);
        let counter = self.emit_result(
            MirInstructionKind::Phi {
                inputs: vec![MirPhiArg {
                    block: count_end,
                    value: initial_count,
                }],
            },
            pos,
        );

        let zero = self.emit_result(MirInstructionKind::Constant(MirConstant::Int(0)), pos);
        let exhausted = self.emit_result(
            MirInstructionKind::Binary {
                op: "小于等于".to_string(),
                left: counter,
                right: zero,
            },
            pos,
        );
        self.blocks[self.current_block].terminator = Some(MirTerminator::Branch {
            condition: exhausted,
            then_block: exit_block,
            else_block: body_block,
            pos,
        });

        self.switch_to(body_block);
        self.loops.push(LoopTargets {
            continue_target: decrement,
            break_target: exit_block,
        });
        let body_result = self.lower_body(body);
        self.loops.pop();
        body_result?;
        self.terminate_jump_if_open(decrement, pos);

        self.switch_to(decrement);
        let one = self.emit_result(MirInstructionKind::Constant(MirConstant::Int(1)), pos);
        let next_count = self.emit_result(
            MirInstructionKind::Binary {
                op: "减".to_string(),
                left: counter,
                right: one,
            },
            pos,
        );
        self.terminate_jump(condition, pos);

        let condition_index = self
            .blocks
            .iter()
            .position(|block| block.id == condition)
            .expect("刚创建的条件块应存在");
        let phi = self.blocks[condition_index]
            .instructions
            .first_mut()
            .expect("条件块首条指令应为计数 Phi");
        let MirInstructionKind::Phi { inputs } = &mut phi.kind else {
            panic!("条件块首条指令应为计数 Phi");
        };
        inputs.push(MirPhiArg {
            block: decrement,
            value: next_count,
        });

        self.switch_to(exit_block);
        Ok(())
    }

    fn lower_foreach(
        &mut self,
        iterable: &HirExpr,
        element: &str,
        index: Option<&str>,
        body: &[HirStmt],
        pos: Position,
    ) -> MirLowerResult<()> {
        let element_declaration = self
            .find_declaration(element, pos, BindingKind::ForElement)?
            .id;
        let element_binding = self.declaration_binding(element_declaration, element, pos)?;
        let index_identity = index
            .map(|name| {
                let declaration = self.find_declaration(name, pos, BindingKind::ForIndex)?;
                let binding = self.declaration_binding(declaration.id, name, pos)?;
                Ok::<_, MirLowerError>((declaration.id, binding))
            })
            .transpose()?;

        let array = self.lower_expr(iterable)?;
        let iterable_end = self.blocks[self.current_block].id;
        let initial = self.emit_result(MirInstructionKind::Constant(MirConstant::Int(0)), pos);

        let condition = self.create_block();
        let body_block = self.create_block();
        let increment = self.create_block();
        let exit_block = self.create_block();
        self.terminate_jump(condition, pos);

        self.switch_to(condition);
        let counter = self.emit_result(
            MirInstructionKind::Phi {
                inputs: vec![MirPhiArg {
                    block: iterable_end,
                    value: initial,
                }],
            },
            pos,
        );
        let len = self.emit_result(MirInstructionKind::ArrayLen { target: array }, pos);
        let exhausted = self.emit_result(
            MirInstructionKind::Binary {
                op: "小于".to_string(),
                left: counter,
                right: len,
            },
            pos,
        );
        self.blocks[self.current_block].terminator = Some(MirTerminator::Branch {
            condition: exhausted,
            then_block: body_block,
            else_block: exit_block,
            pos,
        });

        self.switch_to(body_block);
        let item = self.emit_result(
            MirInstructionKind::IterGet {
                target: array,
                index: counter,
                role: if index.is_some() {
                    MirIterRole::FirstKey
                } else {
                    MirIterRole::FirstValue
                },
            },
            pos,
        );
        self.emit_void(
            MirInstructionKind::Declare {
                declaration: element_declaration,
                binding: element_binding,
                value: item,
            },
            pos,
        );
        if let Some((declaration, binding)) = index_identity {
            let second = self.emit_result(
                MirInstructionKind::IterGet {
                    target: array,
                    index: counter,
                    role: MirIterRole::Second,
                },
                pos,
            );
            self.emit_void(
                MirInstructionKind::Declare {
                    declaration,
                    binding,
                    value: second,
                },
                pos,
            );
        }

        self.loops.push(LoopTargets {
            continue_target: increment,
            break_target: exit_block,
        });
        let body_result = self.lower_body(body);
        self.loops.pop();
        body_result?;
        self.terminate_jump_if_open(increment, pos);

        self.switch_to(increment);
        let one = self.emit_result(MirInstructionKind::Constant(MirConstant::Int(1)), pos);
        let next_index = self.emit_result(
            MirInstructionKind::Binary {
                op: "加".to_string(),
                left: counter,
                right: one,
            },
            pos,
        );
        self.terminate_jump(condition, pos);

        let condition_index = self
            .blocks
            .iter()
            .position(|block| block.id == condition)
            .expect("刚创建的条件块应存在");
        let phi = self.blocks[condition_index]
            .instructions
            .first_mut()
            .expect("条件块首条指令应为计数 Phi");
        let MirInstructionKind::Phi { inputs } = &mut phi.kind else {
            panic!("条件块首条指令应为计数 Phi");
        };
        inputs.push(MirPhiArg {
            block: increment,
            value: next_index,
        });

        self.switch_to(exit_block);
        Ok(())
    }

    fn lower_switch(
        &mut self,
        subject: &Option<HirExpr>,
        branches: &[fan_hir::HirSwitchBranch],
        pos: Position,
    ) -> MirLowerResult<()> {
        let mut default_seen = false;
        for (index, branch) in branches.iter().enumerate() {
            match &branch.kind {
                HirSwitchKind::Match(candidates) => {
                    if subject.is_none() {
                        return Err(
                            self.error(branch.pos, "判断 值匹配分支缺少匹配对象（subject）")
                        );
                    }
                    if candidates.is_empty() {
                        return Err(self.error(branch.pos, "判断 值匹配分支至少需要一个候选"));
                    }
                }
                HirSwitchKind::Default => {
                    if default_seen || index + 1 != branches.len() {
                        return Err(
                            self.error(branch.pos, "判断 Default 必须唯一且位于所有分支末尾")
                        );
                    }
                    default_seen = true;
                }
                HirSwitchKind::Guard(_) => {}
            }
        }

        // subject 是指令临时值，不是隐藏源码绑定；跨 false/miss 块按帧内 Value 读取。
        let subject_value = match subject {
            Some(expr) => Some(self.lower_expr(expr)?),
            None => None,
        };
        let exit = self.create_block();

        for branch in branches {
            if matches!(branch.kind, HirSwitchKind::Default) {
                continue;
            }

            let candidates: &[HirExpr] = match &branch.kind {
                HirSwitchKind::Guard(condition) => std::slice::from_ref(condition),
                HirSwitchKind::Match(candidates) => candidates,
                HirSwitchKind::Default => unreachable!("Default 已单独处理"),
            };
            let subject_value = match (&branch.kind, subject_value) {
                (HirSwitchKind::Match(_), Some(value)) => Some(value),
                _ => None,
            };

            let body = self.create_block();
            let mut last_miss = None;
            for candidate in candidates {
                let condition = self.lower_expr(candidate)?;
                let condition = if let Some(subject) = subject_value {
                    self.emit_result(
                        MirInstructionKind::Binary {
                            op: "等于".to_string(),
                            left: subject,
                            right: condition,
                        },
                        candidate.pos(),
                    )
                } else {
                    condition
                };

                let miss = self.create_block();
                last_miss = Some(miss);
                self.blocks[self.current_block].terminator = Some(MirTerminator::Branch {
                    condition,
                    then_block: body,
                    else_block: miss,
                    pos: candidate.pos(),
                });

                // 最后一个候选的 miss 块承载下一非默认分支或 Default；
                // 多候选时则从该块继续求值下一个候选。
                self.switch_to(miss);
            }

            self.switch_to(body);
            self.lower_body(&branch.body)?;
            self.terminate_jump_if_open(exit, branch.pos);

            // body lowering 会改变 current_block；下一分支必须从最后的 miss 继续。
            self.switch_to(last_miss.expect("每个非默认分支至少有一个候选"));
        }

        if let Some(default) = branches
            .iter()
            .find(|branch| matches!(branch.kind, HirSwitchKind::Default))
        {
            self.lower_body(&default.body)?;
            self.terminate_jump_if_open(exit, default.pos);
        } else {
            self.terminate_jump_if_open(exit, pos);
        }

        self.switch_to(exit);
        Ok(())
    }

    fn lower_loop_jump(&mut self, is_break: bool, pos: Position) -> MirLowerResult<()> {
        let targets = self.loops.last().ok_or_else(|| {
            let statement = if is_break { "跳出" } else { "继续" };
            self.error(
                pos,
                format!(
                    "{statement} 只能出现在 While/Repeat/Times/ForEach 循环内；其他循环尚未支持"
                ),
            )
        })?;
        let target = if is_break {
            targets.break_target
        } else {
            targets.continue_target
        };
        self.terminate_jump(target, pos);

        // 后续源码仍需降级到独立块；本项不做可达性分析或死块删除。
        let continuation = self.create_block();
        self.switch_to(continuation);
        Ok(())
    }

    fn lower_body(&mut self, statements: &[HirStmt]) -> MirLowerResult<()> {
        for statement in statements {
            self.lower_stmt(statement)?;
        }
        Ok(())
    }

    fn lower_multi_decl(
        &mut self,
        names: &[String],
        value: &HirExpr,
        pos: Position,
    ) -> MirLowerResult<()> {
        if names.is_empty() {
            return Err(self.error(pos, "多目标声明至少需要一个名字"));
        }
        let mut targets = Vec::with_capacity(names.len());
        for name in names {
            let declaration = self.find_declaration(name, pos, BindingKind::Local)?;
            let binding = self.declaration_binding(declaration.id, name, pos)?;
            targets.push((declaration.id, binding));
        }

        let values = match value {
            HirExpr::Tuple { elements, .. } if elements.is_empty() => targets
                .iter()
                .map(|_| self.emit_result(MirInstructionKind::Constant(MirConstant::Nil), pos))
                .collect::<Vec<_>>(),
            HirExpr::Tuple { elements, .. } => {
                if elements.len() != names.len() {
                    return Err(self.error(
                        pos,
                        format!(
                            "多目标声明左侧 {} 个名字与右侧 {} 个值数量不等",
                            names.len(),
                            elements.len()
                        ),
                    ));
                }
                elements
                    .iter()
                    .map(|element| self.lower_expr(element))
                    .collect::<MirLowerResult<Vec<_>>>()?
            }
            _ => self.lower_tuple_unpack_values(value, names.len(), pos)?,
        };

        for ((declaration, binding), value) in targets.into_iter().zip(values) {
            self.emit_void(
                MirInstructionKind::Declare {
                    declaration,
                    binding,
                    value,
                },
                pos,
            );
        }
        Ok(())
    }

    fn lower_multi_assign(
        &mut self,
        names: &[String],
        value: &HirExpr,
        pos: Position,
    ) -> MirLowerResult<()> {
        if names.is_empty() {
            return Err(self.error(pos, "多目标赋值至少需要一个名字"));
        }
        let references = names
            .iter()
            .map(|name| Ok(self.find_reference(name, pos, Access::Write)?.id))
            .collect::<MirLowerResult<Vec<_>>>()?;
        let values = match value {
            HirExpr::Tuple { elements, .. } if !elements.is_empty() => {
                if elements.len() != names.len() {
                    return Err(self.error(
                        pos,
                        format!(
                            "多目标赋值左侧 {} 个名字与右侧 {} 个值数量不等",
                            names.len(),
                            elements.len()
                        ),
                    ));
                }
                elements
                    .iter()
                    .map(|element| self.lower_expr(element))
                    .collect::<MirLowerResult<Vec<_>>>()?
            }
            HirExpr::Tuple { .. } => {
                return Err(self.error(
                    pos,
                    format!("多目标赋值左侧 {} 个名字不能解构空 Tuple", names.len()),
                ));
            }
            _ => self.lower_tuple_unpack_values(value, names.len(), pos)?,
        };
        for (reference, value) in references.into_iter().zip(values) {
            self.emit_void(MirInstructionKind::Store { reference, value }, pos);
        }
        Ok(())
    }

    fn lower_tuple_unpack_values(
        &mut self,
        value: &HirExpr,
        expected: usize,
        pos: Position,
    ) -> MirLowerResult<Vec<MirValueId>> {
        let tuple = self.lower_expr(value)?;
        self.emit_void(
            MirInstructionKind::TupleCheckLen {
                target: tuple,
                expected,
            },
            pos,
        );
        (0..expected)
            .map(|index| {
                Ok(self.emit_result(
                    MirInstructionKind::TupleGet {
                        target: tuple,
                        index: index as u32,
                    },
                    pos,
                ))
            })
            .collect()
    }

    fn lower_stmt(&mut self, stmt: &HirStmt) -> MirLowerResult<()> {
        if self.current_block_terminated() {
            let continuation = self.create_block();
            self.switch_to(continuation);
        }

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
            HirStmt::MultiDecl { names, value, pos } => {
                self.lower_multi_decl(names, value, *pos)?;
                Ok(())
            }
            HirStmt::MultiAssign { names, value, pos } => {
                self.lower_multi_assign(names, value, *pos)?;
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
            HirStmt::CompoundAssign {
                target,
                op,
                value,
                pos,
            } => {
                if !matches!(op.as_str(), "加" | "减" | "乘" | "除") {
                    return Err(self.error(*pos, format!("未知复合赋值运算符：{op}")));
                }
                let address = self.lower_rmw_address(target, *pos)?;
                let old = self.emit_rmw_old(address, *pos);
                let right = self.lower_expr(value)?;
                let computed = self.emit_result(
                    MirInstructionKind::Binary {
                        op: op.clone(),
                        left: old,
                        right,
                    },
                    *pos,
                );
                self.emit_rmw_write(address, computed, *pos);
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
            HirStmt::IndexAssign {
                target,
                index,
                value,
                pos,
            } => {
                let target = self.lower_expr(target)?;
                let index = self.lower_expr(index)?;
                let value = self.lower_expr(value)?;
                self.emit_void(
                    MirInstructionKind::IndexSet {
                        target,
                        index,
                        value,
                    },
                    *pos,
                );
                Ok(())
            }
            HirStmt::Expr(expr) => {
                let _ = self.lower_expr(expr)?;
                Ok(())
            }
            HirStmt::If {
                branches,
                else_,
                pos,
            } => self.lower_if(branches, else_.as_deref(), *pos),
            HirStmt::While {
                condition,
                body,
                pos,
            } => self.lower_while(condition, body, *pos),
            HirStmt::Repeat { body, until, pos } => self.lower_repeat(body, until, *pos),
            HirStmt::Times { count, body, pos } => self.lower_times(count, body, *pos),
            HirStmt::ForEach {
                iterable,
                element,
                index,
                body,
                pos,
            } => self.lower_foreach(iterable, element, index.as_deref(), body, *pos),
            HirStmt::Switch {
                subject,
                branches,
                pos,
            } => self.lower_switch(subject, branches, *pos),
            HirStmt::Break(pos) => self.lower_loop_jump(true, *pos),
            HirStmt::Continue(pos) => self.lower_loop_jump(false, *pos),
            HirStmt::Return(values, pos) => self.lower_return(values, *pos),
            other => Err(self.error(
                statement_position(other),
                format!("当前 MIR 降级尚未支持语句：{}", stmt_kind(other)),
            )),
        }
    }

    fn lower_interp_string(
        &mut self,
        parts: &[String],
        exprs: &[HirExpr],
        pos: Position,
    ) -> MirLowerResult<MirValueId> {
        if parts.len() != exprs.len() + 1 {
            return Err(self.error(
                pos,
                format!(
                    "插值字符串 parts 数量 {} 必须为 exprs 数量 {} 加一",
                    parts.len(),
                    exprs.len()
                ),
            ));
        }
        let mut accumulated = None;
        for (index, part) in parts.iter().enumerate() {
            if !part.is_empty() {
                let segment = self.emit_result(
                    MirInstructionKind::Constant(MirConstant::Str(part.clone())),
                    pos,
                );
                accumulated = Some(self.append_interp_segment(accumulated, segment, pos));
            }
            if let Some(expr) = exprs.get(index) {
                let operand = self.lower_expr(expr)?;
                let segment =
                    self.emit_result(MirInstructionKind::Stringify { operand }, expr.pos());
                accumulated = Some(self.append_interp_segment(accumulated, segment, pos));
            }
        }
        Ok(accumulated.unwrap_or_else(|| {
            self.emit_result(
                MirInstructionKind::Constant(MirConstant::Str(String::new())),
                pos,
            )
        }))
    }

    fn append_interp_segment(
        &mut self,
        accumulated: Option<MirValueId>,
        segment: MirValueId,
        pos: Position,
    ) -> MirValueId {
        match accumulated {
            Some(left) => self.emit_result(
                MirInstructionKind::Binary {
                    op: "加".to_string(),
                    left,
                    right: segment,
                },
                pos,
            ),
            None => segment,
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
            HirExpr::InterpStr { parts, exprs, .. } => self.lower_interp_string(parts, exprs, pos),
            HirExpr::Char(value, _) => {
                Ok(self.emit_result(MirInstructionKind::Constant(MirConstant::Char(*value)), pos))
            }
            HirExpr::Nil(_) => {
                Ok(self.emit_result(MirInstructionKind::Constant(MirConstant::Nil), pos))
            }
            HirExpr::Ident { name, .. } => {
                let reference = self.find_reference(name, pos, Access::Read)?;
                self.reject_root_function_value(reference)?;
                Ok(self.emit_result(
                    MirInstructionKind::Load {
                        reference: reference.id,
                    },
                    pos,
                ))
            }
            HirExpr::Call {
                name, args, mixfix, ..
            } => {
                if mixfix.is_some() {
                    return Err(self.error(pos, "mixfix 分段调用尚未支持"));
                }
                let has_spread = args.iter().any(|arg| matches!(arg, HirExpr::Spread { .. }));
                let reference_id = self.find_call_reference(name, pos)?.id;
                let reference = self
                    .analysis
                    .references
                    .get(reference_id.index as usize)
                    .expect("刚验证的 Call 引用应存在");
                let target = match &reference.resolution {
                    Resolution::NativeAlias { .. } => {
                        self.validate_native_call(reference)?;
                        if has_spread {
                            return Err(self.error(pos, "NativeAlias 调用的展开实参尚未支持"));
                        }
                        None
                    }
                    _ => Some(self.direct_call_target(reference)?),
                };
                let mut call_args = Vec::with_capacity(args.len());
                for arg in args {
                    let (value, spread) = match arg {
                        HirExpr::Spread { value, pos } => {
                            let source = self.lower_expr(value)?;
                            let empty = self.emit_result(
                                MirInstructionKind::ArrayLiteral {
                                    elements: Vec::new(),
                                },
                                *pos,
                            );
                            let snapshot = self.emit_result(
                                MirInstructionKind::ArrayConcat {
                                    left: empty,
                                    right: source,
                                },
                                *pos,
                            );
                            (snapshot, true)
                        }
                        other => (self.lower_expr(other)?, false),
                    };
                    call_args.push(MirCallArg { value, spread });
                }
                Ok(self.emit_result(
                    MirInstructionKind::Call {
                        reference: reference_id,
                        target,
                        args: call_args,
                    },
                    pos,
                ))
            }
            HirExpr::Array { elements, .. } => {
                if !elements
                    .iter()
                    .any(|element| matches!(element, HirExpr::Spread { .. }))
                {
                    let mut values = Vec::with_capacity(elements.len());
                    for element in elements {
                        values.push(self.lower_expr(element)?);
                    }
                    return Ok(self
                        .emit_result(MirInstructionKind::ArrayLiteral { elements: values }, pos));
                }

                let mut result = self.emit_result(
                    MirInstructionKind::ArrayLiteral {
                        elements: Vec::new(),
                    },
                    pos,
                );
                for element in elements {
                    let right = match element {
                        HirExpr::Spread { value, .. } => self.lower_expr(value)?,
                        _ => {
                            let value = self.lower_expr(element)?;
                            self.emit_result(
                                MirInstructionKind::ArrayLiteral {
                                    elements: vec![value],
                                },
                                pos,
                            )
                        }
                    };
                    result = self.emit_result(
                        MirInstructionKind::ArrayConcat {
                            left: result,
                            right,
                        },
                        pos,
                    );
                }
                Ok(result)
            }
            HirExpr::Dict { pairs, .. } => {
                if !pairs.iter().any(|pair| pair.spread) {
                    let mut entries = Vec::with_capacity(pairs.len());
                    for pair in pairs {
                        let Some(key) = &pair.key else {
                            return Err(self.error(pos, "非展开字典对缺少 key 表达式"));
                        };
                        let key = self.lower_expr(key)?;
                        let value = self.lower_expr(&pair.value)?;
                        entries.push(MirDictEntry { key, value });
                    }
                    return Ok(self.emit_result(MirInstructionKind::DictLiteral { entries }, pos));
                }

                let mut result = self.emit_result(
                    MirInstructionKind::DictLiteral {
                        entries: Vec::new(),
                    },
                    pos,
                );
                for pair in pairs {
                    let right = if pair.spread {
                        if pair.key.is_some() {
                            return Err(self.error(pos, "含 Spread 的字典对不得包含 key 表达式"));
                        }
                        self.lower_expr(&pair.value)?
                    } else {
                        let Some(key) = &pair.key else {
                            return Err(self.error(pos, "非展开字典对缺少 key 表达式"));
                        };
                        let key = self.lower_expr(key)?;
                        let value = self.lower_expr(&pair.value)?;
                        self.emit_result(
                            MirInstructionKind::DictLiteral {
                                entries: vec![MirDictEntry { key, value }],
                            },
                            pos,
                        )
                    };
                    result = self.emit_result(
                        MirInstructionKind::DictMerge {
                            left: result,
                            right,
                        },
                        pos,
                    );
                }
                Ok(result)
            }
            HirExpr::Index { target, index, .. } => {
                let target = self.lower_expr(target)?;
                let index = self.lower_expr(index)?;
                Ok(self.emit_result(MirInstructionKind::IndexGet { target, index }, pos))
            }
            HirExpr::Slice {
                target, low, high, ..
            } => {
                let target = self.lower_expr(target)?;
                let low = low
                    .as_deref()
                    .map(|expr| self.lower_expr(expr))
                    .transpose()?;
                let high = high
                    .as_deref()
                    .map(|expr| self.lower_expr(expr))
                    .transpose()?;
                Ok(self.emit_result(MirInstructionKind::ArraySlice { target, low, high }, pos))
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
            HirExpr::Update {
                target, op, prefix, ..
            } => {
                if !matches!(op.as_str(), "加" | "减") {
                    return Err(self.error(pos, format!("未知自增自减运算符：{op}")));
                }
                let address = self.lower_rmw_address(target, pos)?;
                let old = self.emit_rmw_old(address, pos);
                let one = self.emit_result(MirInstructionKind::Constant(MirConstant::Int(1)), pos);
                let new = self.emit_result(
                    MirInstructionKind::Binary {
                        op: op.clone(),
                        left: old,
                        right: one,
                    },
                    pos,
                );
                self.emit_rmw_write(address, new, pos);
                Ok(if *prefix { new } else { old })
            }
            HirExpr::Binary {
                op, left, right, ..
            } => {
                if matches!(op.as_str(), "且" | "或" | "&&" | "||") {
                    return self.lower_short_circuit(op, left, right, pos);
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
            HirExpr::TypeTest {
                object, type_name, ..
            } => {
                let target = primitive_type_target(type_name).ok_or_else(|| {
                    self.error(
                        pos,
                        format!("TypeTest 仅支持八种基本类型，不支持目标：{type_name}"),
                    )
                })?;
                let operand = self.lower_expr(object)?;
                Ok(self.emit_result(MirInstructionKind::TypeTest { operand, target }, pos))
            }
            HirExpr::TypeCast {
                object, type_name, ..
            } => {
                let target = primitive_type_target(type_name).ok_or_else(|| {
                    self.error(
                        pos,
                        format!("TypeCast 仅支持八种基本类型，不支持目标：{type_name}"),
                    )
                })?;
                let operand = self.lower_expr(object)?;
                Ok(self.emit_result(MirInstructionKind::TypeCast { operand, target }, pos))
            }
            other => Err(self.error(
                pos,
                format!("当前 MIR 降级尚未支持表达式：{}", expr_kind(other)),
            )),
        }
    }

    fn lower_rmw_address(&mut self, target: &HirExpr, pos: Position) -> MirLowerResult<RmwAddress> {
        if let HirExpr::Index {
            target: container,
            index,
            ..
        } = target
        {
            let container = self.lower_expr(container)?;
            let index = self.lower_expr(index)?;
            return Ok(RmwAddress::Index {
                target: container,
                index,
            });
        }
        Ok(RmwAddress::Local(self.local_rmw_reference(target, pos)?.id))
    }

    fn emit_rmw_old(&mut self, address: RmwAddress, pos: Position) -> MirValueId {
        match address {
            RmwAddress::Local(reference) => {
                self.emit_result(MirInstructionKind::Load { reference }, pos)
            }
            RmwAddress::Index { target, index } => {
                self.emit_result(MirInstructionKind::IndexGet { target, index }, pos)
            }
        }
    }

    fn emit_rmw_write(&mut self, address: RmwAddress, value: MirValueId, pos: Position) {
        match address {
            RmwAddress::Local(reference) => {
                self.emit_void(MirInstructionKind::Store { reference, value }, pos);
            }
            RmwAddress::Index { target, index } => {
                self.emit_void(
                    MirInstructionKind::IndexSet {
                        target,
                        index,
                        value,
                    },
                    pos,
                );
            }
        }
    }

    fn local_rmw_reference(
        &self,
        target: &HirExpr,
        pos: Position,
    ) -> MirLowerResult<&NameReference> {
        let HirExpr::Ident { name, .. } = target else {
            return Err(self.error(
                target.pos(),
                "读改写只支持当前函数内的参数/局部标识符或 Index 目标，不支持成员、调用或其他目标",
            ));
        };
        let reference = self.find_reference(name, pos, Access::ReadWrite)?;
        let Resolution::Resolved {
            binding,
            captured: false,
            ..
        } = &reference.resolution
        else {
            return Err(self.error(
                pos,
                format!("{name} 的读改写不是当前函数内的普通局部绑定，拒绝降级"),
            ));
        };
        let binding_record = self
            .analysis
            .binding(*binding)
            .ok_or_else(|| self.error(pos, format!("{name} 的读改写绑定 {binding:?} 不存在")))?;
        if binding_record.root
            || !matches!(
                binding_record.kind,
                BindingKind::Parameter | BindingKind::Local
            )
        {
            return Err(self.error(
                pos,
                format!(
                    "{name} 的绑定种类为 {:?}，读改写仅支持 Parameter/Local",
                    binding_record.kind
                ),
            ));
        }
        self.reference_resolution(reference)?;
        Ok(reference)
    }

    fn find_call_reference(&self, name: &str, pos: Position) -> MirLowerResult<&NameReference> {
        let mut candidates = self.analysis.references.iter().filter(|reference| {
            reference.name == name
                && reference.pos == pos
                && matches!(
                    reference.resolution,
                    Resolution::Resolved {
                        access: Access::Call,
                        ..
                    } | Resolution::RuntimeFallback {
                        access: Access::Call
                    } | Resolution::NativeAlias { .. }
                        | Resolution::SpecialCall { .. }
                        | Resolution::ImportedMember { .. }
                        | Resolution::DynamicMember { .. }
                )
        });
        let reference = candidates.next().ok_or_else(|| {
            self.error(
                pos,
                format!("找不到 {name} 的 Call 名字引用（名字与位置必须唯一匹配）"),
            )
        })?;
        if candidates.next().is_some() {
            return Err(self.error(
                pos,
                format!("{name} 在同一位置匹配多个 Call 引用，拒绝猜测身份"),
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
        Ok(reference)
    }

    fn reject_root_function_value(&self, reference: &NameReference) -> MirLowerResult<()> {
        let Resolution::Resolved { binding, .. } = &reference.resolution else {
            return Ok(());
        };
        let Some(declaration) = self.analysis.declaration(
            self.analysis
                .binding(*binding)
                .ok_or_else(|| {
                    self.error(
                        reference.pos,
                        format!("名字引用 {reference:?} 的绑定不存在"),
                    )
                })?
                .declaration,
        ) else {
            return Ok(());
        };
        if declaration.kind == BindingKind::RootFunction {
            return Err(self.error(
                reference.pos,
                format!(
                    "{} 是顶层函数；当前只支持直接 Call，不支持把根函数作为普通函数值读取",
                    reference.name
                ),
            ));
        }
        Ok(())
    }

    fn validate_native_call(&self, reference: &NameReference) -> MirLowerResult<()> {
        let pos = reference.pos;
        let name = &reference.name;
        let Resolution::NativeAlias { binding, spec } = &reference.resolution else {
            return Err(self.error(pos, format!("{name} 不是 NativeAlias 调用")));
        };
        if spec.is_empty() {
            return Err(self.error(pos, format!("{name} 的 native 契约名为空，拒绝降级")));
        }
        if binding.module != self.analysis.module {
            return Err(self.error(pos, format!("{name} 的 native 目标属于其他模块")));
        }
        let binding_record = self
            .analysis
            .binding(*binding)
            .ok_or_else(|| self.error(pos, format!("{name} 的 native 绑定 {binding:?} 不存在")))?;
        let binding_declaration = self.analysis.declaration(binding_record.declaration);
        if binding_declaration
            .as_ref()
            .and_then(|declaration| declaration.binding)
            != Some(*binding)
        {
            return Err(self.error(
                pos,
                format!("{name} 的 native 绑定 {binding:?} 的所属声明未指回该绑定"),
            ));
        }

        let declarations: Vec<_> = self
            .analysis
            .declarations
            .iter()
            .filter(|declaration| declaration.binding == Some(*binding))
            .collect();
        if declarations.len() != 1
            || declarations[0].kind != BindingKind::RootFunction
            || declarations[0].native_spec.as_ref() != Some(spec)
        {
            return Err(self.error(
                pos,
                format!("{name} 的 NativeAlias 与唯一 native RootFunction 声明不一致，拒绝降级"),
            ));
        }
        let target = declarations[0];
        let function_matches = self.program.functions.iter().filter(|function| {
            function.name == target.name
                && function.pos == target.pos
                && function
                    .native
                    .as_ref()
                    .is_some_and(|native| native.spec == *spec)
        });
        if function_matches.count() != 1 {
            return Err(self.error(
                pos,
                format!("{name} 的 native 声明不能唯一对应 HIR 顶层函数及契约 {spec}"),
            ));
        }
        Ok(())
    }

    fn direct_call_target(&self, reference: &NameReference) -> MirLowerResult<DeclarationId> {
        let pos = reference.pos;
        let name = &reference.name;
        let Resolution::Resolved { binding, .. } = &reference.resolution else {
            return Err(self.error(
                pos,
                format!(
                    "仅支持同模块根函数直接调用；{name} 的调用分类为 {:?}",
                    reference.resolution
                ),
            ));
        };
        self.reference_resolution(reference)?;
        if binding.module != self.analysis.module {
            return Err(self.error(pos, format!("{name} 的调用目标属于其他模块")));
        }
        let binding_record = self
            .analysis
            .binding(*binding)
            .ok_or_else(|| self.error(pos, format!("{name} 的调用绑定 {binding:?} 不存在")))?;
        if !binding_record.root {
            return Err(self.error(
                pos,
                format!("{name} 是局部或非根词法捕获的函数值，不能静态绑定到根函数"),
            ));
        }

        let declarations: Vec<_> = self
            .analysis
            .declarations
            .iter()
            .filter(|declaration| declaration.binding == Some(*binding))
            .collect();
        if declarations.len() != 1
            || declarations[0].kind != BindingKind::RootFunction
            || declarations[0].native_spec.is_some()
        {
            return Err(self.error(
                pos,
                format!("{name} 的调用绑定不是唯一的非 native 普通根函数声明，拒绝静态绑定"),
            ));
        }
        let target = declarations[0];
        let function_matches = self
            .program
            .functions
            .iter()
            .filter(|function| function.name == target.name && function.pos == target.pos)
            .count();
        if function_matches != 1 {
            return Err(self.error(
                pos,
                format!("{name} 的目标声明不能唯一对应 HIR 顶层函数，拒绝猜测函数下标"),
            ));
        }

        let rewritten = self.analysis.references.iter().any(|candidate| {
            matches!(
                &candidate.resolution,
                Resolution::Resolved {
                    binding: rewritten,
                    access: Access::Write | Access::ReadWrite,
                    ..
                } if rewritten == binding
            )
        });
        if rewritten {
            return Err(self.error(
                pos,
                format!("{name} 的根函数绑定存在 Write/ReadWrite 引用，可能已被重写，不能直接调用"),
            ));
        }
        Ok(target.id)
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

fn is_supported_signature_type(name: &str) -> bool {
    name == "空" || primitive_type_target(name).is_some()
}

fn primitive_type_target(name: &str) -> Option<MirPrimitiveType> {
    Some(match name {
        "整数" => MirPrimitiveType::Integer,
        "小数" => MirPrimitiveType::Float,
        "字符串" => MirPrimitiveType::String,
        "布尔" => MirPrimitiveType::Boolean,
        "字节" => MirPrimitiveType::Byte,
        "字符" => MirPrimitiveType::Char,
        "数组" => MirPrimitiveType::Array,
        "字典" => MirPrimitiveType::Dict,
        _ => return None,
    })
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
                    MirInstructionKind::Stringify { operand } => {
                        format!("stringify v{} -> v{}", operand.index, result.unwrap())
                    }
                    MirInstructionKind::TypeTest { operand, target } => format!(
                        "type-test {target:?} v{} -> v{}",
                        operand.index,
                        result.unwrap()
                    ),
                    MirInstructionKind::TypeCast { operand, target } => format!(
                        "type-cast {target:?} v{} -> v{}",
                        operand.index,
                        result.unwrap()
                    ),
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
                    MirInstructionKind::ArrayLiteral { elements } => format!(
                        "array [{}] -> v{}",
                        elements
                            .iter()
                            .map(|value| format!("v{}", value.index))
                            .collect::<Vec<_>>()
                            .join(", "),
                        result.unwrap()
                    ),
                    MirInstructionKind::DictLiteral { entries } => format!(
                        "dict [{}] -> v{}",
                        entries
                            .iter()
                            .map(|entry| format!("v{}:v{}", entry.key.index, entry.value.index))
                            .collect::<Vec<_>>()
                            .join(", "),
                        result.unwrap()
                    ),
                    MirInstructionKind::ArrayConcat { left, right }
                    | MirInstructionKind::DictMerge { left, right } => format!(
                        "concat v{} v{} -> v{}",
                        left.index,
                        right.index,
                        result.unwrap()
                    ),
                    MirInstructionKind::ArrayLen { target } => {
                        format!("array-len v{} -> v{}", target.index, result.unwrap())
                    }
                    MirInstructionKind::ArraySlice { target, low, high } => format!(
                        "array-slice v{}[{}:{}] -> v{}",
                        target.index,
                        low.map(|value| format!("v{}", value.index))
                            .unwrap_or_else(|| "*".to_string()),
                        high.map(|value| format!("v{}", value.index))
                            .unwrap_or_else(|| "*".to_string()),
                        result.unwrap()
                    ),
                    MirInstructionKind::IterGet {
                        target,
                        index,
                        role,
                    } => format!(
                        "iter-get {role:?} v{} v{} -> v{}",
                        target.index,
                        index.index,
                        result.unwrap()
                    ),
                    MirInstructionKind::IndexGet { target, index } => format!(
                        "index-get v{} v{} -> v{}",
                        target.index,
                        index.index,
                        result.unwrap()
                    ),
                    MirInstructionKind::IndexSet {
                        target,
                        index,
                        value,
                    } => format!(
                        "index-set v{} v{} v{}",
                        target.index, index.index, value.index
                    ),
                    MirInstructionKind::TupleCheckLen { target, expected } => {
                        format!("tuple-check-len v{} == {expected}", target.index)
                    }
                    MirInstructionKind::TupleGet { target, index } => format!(
                        "tuple-get v{}[{index}] -> v{}",
                        target.index,
                        result.unwrap()
                    ),
                    MirInstructionKind::Call { .. } => "call".to_string(),
                    MirInstructionKind::IndirectCall { .. } => "indirect-call".to_string(),
                    MirInstructionKind::Phi { inputs } => format!(
                        "phi -> v{} [{}]",
                        result.unwrap(),
                        inputs
                            .iter()
                            .map(|input| format!("b{}:v{}", input.block.index, input.value.index))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                }
            })
            .collect()
    }

    fn return_blocks(function: &MirFunction) -> Vec<&MirBlock> {
        function
            .blocks
            .iter()
            .filter(|block| matches!(block.terminator, Some(MirTerminator::Return { .. })))
            .collect()
    }

    fn return_block(function: &MirFunction) -> &MirBlock {
        let returns = return_blocks(function);
        assert_eq!(returns.len(), 1, "应恰有一个 Return：{function:#?}");
        returns[0]
    }

    fn return_values(function: &MirFunction) -> Vec<u32> {
        match return_block(function).terminator.as_ref().unwrap() {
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
    fn 且或生成显式分支和phi且保留左右值() {
        for op in ["且", "&&", "或", "||"] {
            let source = format!("定义 函数 f(任意 x, 任意 y)\n返回 x {op} y\n结束\n");
            let (program, analysis) = fixture(&source);
            let function = lower_first(&program, &analysis).unwrap();
            assert_eq!(function.blocks.len(), 4, "{op}: {function:#?}");
            let loads = function
                .blocks
                .iter()
                .flat_map(|block| &block.instructions)
                .filter(|instruction| matches!(instruction.kind, MirInstructionKind::Load { .. }))
                .count();
            assert_eq!(loads, 2, "x/y 各只求值一次：{function:#?}");
            let branch = function.blocks[0].terminator.as_ref().unwrap();
            let expected = match op {
                "且" | "&&" => (1, 2),
                _ => (2, 1),
            };
            match branch {
                MirTerminator::Branch {
                    condition,
                    then_block,
                    else_block,
                    ..
                } => {
                    assert_eq!(condition.index, 2);
                    assert_eq!(then_block.index, expected.0, "{op}");
                    assert_eq!(else_block.index, expected.1, "{op}");
                }
                other => panic!("{op} 应为 Branch：{other:?}"),
            }
            assert!(matches!(
                function.blocks[1].terminator,
                Some(MirTerminator::Jump { target, .. }) if target.index == 3
            ));
            assert!(matches!(
                function.blocks[2].terminator,
                Some(MirTerminator::Jump { target, .. }) if target.index == 3
            ));
            let MirInstructionKind::Phi { inputs } = &function.blocks[3].instructions[0].kind
            else {
                panic!("汇合块首条应为 Phi：{function:#?}");
            };
            assert_eq!(inputs.len(), 2);
            assert_eq!((inputs[0].block.index, inputs[0].value.index), (2, 2));
            assert_eq!((inputs[1].block.index, inputs[1].value.index), (1, 3));
            assert_eq!(function.blocks[3].instructions[0].result.unwrap().index, 4);
            assert_eq!(return_values(&function), vec![4]);
            validate_module(&module_with(function, analysis)).unwrap();
        }
    }

    #[test]
    fn 嵌套左右短路使用实际结束块并可确定性重复() {
        for (source, expected_inputs) in [
            (
                "定义 函数 f(任意 x, 任意 y, 任意 z)\n返回 (x 或 y) 且 z\n结束\n",
                [(5, 5), (4, 6)],
            ),
            (
                "定义 函数 f(任意 x, 任意 y, 任意 z)\n返回 x 且 (y 或 z)\n结束\n",
                [(2, 3), (6, 6)],
            ),
        ] {
            let (program, analysis) = fixture(source);
            let first = lower_first(&program, &analysis).unwrap();
            let second = lower_first(&program, &analysis).unwrap();
            assert_eq!(first, second);
            validate_module(&module_with(first.clone(), analysis.clone())).unwrap();
            let outer_merge = return_block(&first);
            let MirInstructionKind::Phi { inputs } = &outer_merge.instructions[0].kind else {
                panic!("最外层最后块应以 Phi 开始：{first:#?}");
            };
            let actual_inputs: Vec<_> = inputs
                .iter()
                .map(|input| (input.block.index, input.value.index))
                .collect();
            assert_eq!(actual_inputs, expected_inputs, "{source}");
            for input in inputs {
                let source_block = first
                    .blocks
                    .iter()
                    .find(|block| block.id == input.block)
                    .unwrap();
                let reaches = source_block.terminator.as_ref().is_some_and(|term| {
                    terminator_targets_for_test(term).contains(&outer_merge.id)
                });
                assert!(reaches, "{source}: {input:#?}");
            }
        }
    }

    fn assert_branch(function: &MirFunction, block: u32, then: u32, otherwise: u32) {
        match function.blocks[block as usize].terminator.as_ref().unwrap() {
            MirTerminator::Branch {
                then_block,
                else_block,
                ..
            } => {
                assert_eq!(then_block.index, then, "{function:#?}");
                assert_eq!(else_block.index, otherwise, "{function:#?}");
            }
            other => panic!("块 {block} 应为 Branch：{other:?}"),
        }
    }

    fn assert_jump(function: &MirFunction, block: u32, target: u32) {
        match function.blocks[block as usize].terminator.as_ref().unwrap() {
            MirTerminator::Jump { target: actual, .. } => {
                assert_eq!(actual.index, target, "{function:#?}");
            }
            other => panic!("块 {block} 应为 Jump：{other:?}"),
        }
    }

    fn terminator_targets_for_test(terminator: &MirTerminator) -> Vec<MirBlockId> {
        match terminator {
            MirTerminator::Jump { target, .. } => vec![*target],
            MirTerminator::Branch {
                then_block,
                else_block,
                ..
            } => vec![*then_block, *else_block],
            MirTerminator::Return { .. } => vec![],
        }
    }

    #[test]
    fn 短路可出现在声明赋值表达式语句和隐式返回中() {
        let source = "\
定义 函数 f(任意 x, 任意 y)
变量 a = x 且 y
a = x 或 y
(a 且 x)
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        assert!(function.blocks.len() >= 10, "{function:#?}");
        let returned = return_block(&function);
        let Some(last) = returned.instructions.last() else {
            panic!("隐式返回前应生成 Nil：{function:#?}");
        };
        assert!(matches!(
            last.kind,
            MirInstructionKind::Constant(MirConstant::Nil)
        ));
        let nil = last.result.unwrap();
        match returned.terminator.as_ref().unwrap() {
            MirTerminator::Return { values, .. } => assert_eq!(values, &[nil]),
            other => panic!("最终应为 Return：{other:?}"),
        }
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 如果否则和否则如果生成顺序条件与同一汇合块() {
        let cases = [
            (
                "定义 函数 f(任意 x)\n如果 x 那么\nx = 1\n结束\n返回 x\n结束\n",
                3,
                vec![(0, 2, 1)],
                vec![(2, 1)],
            ),
            (
                "定义 函数 f(任意 x)\n如果 x 那么\nx = 1\n否则\nx = 2\n结束\n返回 x\n结束\n",
                4,
                vec![(0, 2, 3)],
                vec![(2, 1), (3, 1)],
            ),
            (
                "定义 函数 f(任意 x)\n如果 x 那么\nx = 1\n否则如果 x 那么\nx = 2\n否则\nx = 3\n结束\n返回 x\n结束\n",
                6,
                vec![(0, 2, 3), (3, 4, 5)],
                vec![(2, 1), (4, 1), (5, 1)],
            ),
        ];
        for (source, block_count, branches, jumps) in cases {
            let (program, analysis) = fixture(source);
            let function = lower_first(&program, &analysis).unwrap();
            assert_eq!(function.blocks.len(), block_count, "{function:#?}");
            for (block, then, otherwise) in branches {
                assert_branch(&function, block, then, otherwise);
            }
            for (block, target) in jumps {
                assert_jump(&function, block, target);
            }
            assert_eq!(return_values(&function).len(), 1);
            validate_module(&module_with(function.clone(), analysis.clone())).unwrap();
            assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        }
    }

    #[test]
    fn 嵌套if短路和分支声明使用实际结束块与独立绑定() {
        let source = "\
定义 函数 f(任意 x, 任意 y)
如果 x 且 y 那么
变量 a = 1
如果 a 那么
a = 2
否则
a = 3
结束
否则如果 y 那么
变量 b = x
b = 4
结束
返回 x
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        validate_module(&module_with(function.clone(), analysis.clone())).unwrap();
        assert_branch(&function, 0, 2, 3);
        assert_jump(&function, 2, 4);
        assert_jump(&function, 3, 4);
        assert_branch(&function, 4, 5, 6);
        assert_branch(&function, 5, 8, 9);
        assert_jump(&function, 8, 7);
        assert_jump(&function, 9, 7);
        assert_jump(&function, 7, 1);
        assert_branch(&function, 6, 10, 1);
        assert_jump(&function, 10, 1);

        let declarations: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter_map(|instruction| match instruction.kind {
                MirInstructionKind::Declare { binding, .. } => Some(binding),
                _ => None,
            })
            .collect();
        assert_eq!(declarations.len(), 2, "{function:#?}");
        assert_ne!(declarations[0], declarations[1]);
        assert_eq!(return_values(&function).len(), 1);
    }

    #[test]
    fn 无返回时从if汇合块补nil且重复降级一致() {
        let source = "定义 函数 f(任意 x)\n如果 x 那么\n(x 或 x)\n结束\n结束\n";
        let (program, analysis) = fixture(source);
        let first = lower_first(&program, &analysis).unwrap();
        let second = lower_first(&program, &analysis).unwrap();
        assert_eq!(first, second);
        let returned = return_block(&first);
        assert!(matches!(
            returned.instructions.last().map(|i| &i.kind),
            Some(MirInstructionKind::Constant(MirConstant::Nil))
        ));
        validate_module(&module_with(first, analysis)).unwrap();
    }

    #[test]
    fn repeat先进入body再按until条件退出或回边() {
        let source = "\
定义 函数 f(任意 x)
重复
x = x 减 1
直到 x
结束
返回 x
结束
";
        let (program, analysis) = fixture(source);
        let first = lower_first(&program, &analysis).unwrap();
        assert_eq!(first.blocks.len(), 4, "{first:#?}");
        assert_jump(&first, 0, 1);
        assert_jump(&first, 1, 2);
        assert_branch(&first, 2, 3, 1);
        assert_eq!(return_block(&first).id.index, 3);
        assert_eq!(return_values(&first).len(), 1);
        validate_module(&module_with(first.clone(), analysis.clone())).unwrap();
        assert_eq!(lower_first(&program, &analysis).unwrap(), first);
    }

    #[test]
    fn repeat的continue回到完整短路until且break前往exit() {
        let source = "\
定义 函数 f(任意 x, 任意 y)
重复
继续
跳出
直到 x 且 y
结束
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        assert_eq!(function.blocks.len(), 9, "{function:#?}");
        assert_jump(&function, 0, 1);
        assert_jump(&function, 1, 2);
        assert_jump(&function, 4, 3);
        assert_jump(&function, 5, 2);
        assert_branch(&function, 8, 3, 1);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn while和repeat混合嵌套使用最内层目标() {
        let cases = [
            (
                "\
定义 函数 f(任意 x)
当 x 循环
重复
如果 x 那么
跳出
否则
继续
结束
直到 x
结束
结束
结束
",
                vec![(0, 1, 2), (3, 7, 8), (4, 5, 3)],
                vec![(1, 3), (7, 5), (8, 4), (9, 6), (10, 6), (6, 4), (5, 0)],
                2,
            ),
            (
                "\
定义 函数 f(任意 x)
重复
当 x 循环
如果 x 那么
跳出
否则
继续
结束
结束
直到 x
结束
结束
",
                vec![(1, 4, 5), (4, 7, 8), (2, 3, 1)],
                vec![(0, 1), (7, 5), (8, 1), (9, 6), (10, 6), (6, 1), (5, 2)],
                3,
            ),
        ];

        for (source, branches, jumps, return_id) in cases {
            let (program, analysis) = fixture(source);
            let function = lower_first(&program, &analysis).unwrap();
            assert_eq!(function.blocks.len(), 11, "{source}: {function:#?}");
            for (block, then, otherwise) in branches {
                assert_branch(&function, block, then, otherwise);
            }
            for (block, target) in jumps {
                assert_jump(&function, block, target);
            }
            assert_eq!(return_block(&function).id.index, return_id);
            validate_module(&module_with(function, analysis)).unwrap();
        }
    }

    #[test]
    fn repeat中break后的赋值保留在续接块() {
        let source = "\
定义 函数 f(任意 x)
重复
跳出
x = 1
直到 x
结束
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        assert_eq!(function.blocks.len(), 5, "{function:#?}");
        assert_jump(&function, 1, 3);
        assert_jump(&function, 4, 2);
        assert!(function.blocks[1].instructions.is_empty());
        assert!(function.blocks[4]
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.kind, MirInstructionKind::Store { .. })));
        assert_branch(&function, 2, 3, 1);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn while生成条件分支回边和唯一退出块() {
        let source = "\
定义 函数 f(任意 x)
当 x 循环
x = x 减 1
结束
返回 x
结束
";
        let (program, analysis) = fixture(source);
        let first = lower_first(&program, &analysis).unwrap();
        assert_eq!(first.blocks.len(), 3, "{first:#?}");
        assert_branch(&first, 0, 1, 2);
        assert_jump(&first, 1, 0);
        assert_eq!(return_block(&first).id.index, 2);
        assert_eq!(return_values(&first).len(), 1);
        validate_module(&module_with(first.clone(), analysis.clone())).unwrap();
        assert_eq!(lower_first(&program, &analysis).unwrap(), first);
    }

    #[test]
    fn continue回到短路条件起始块且break前往同一循环退出块() {
        let source = "\
定义 函数 f(任意 x, 任意 y)
当 x 且 y 循环
继续
跳出
结束
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        assert_eq!(function.blocks.len(), 8, "{function:#?}");
        assert_branch(&function, 3, 4, 5);
        assert_jump(&function, 4, 0);
        assert_jump(&function, 6, 5);
        assert_jump(&function, 7, 0);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 嵌套while和if中的跳转使用最内层目标() {
        let source = "\
定义 函数 f(任意 x)
当 x 循环
当 x 循环
如果 x 那么
跳出
否则
继续
结束
结束
结束
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        assert_eq!(function.blocks.len(), 10, "{function:#?}");

        // 外层：0 条件、1 body、2 退出；内层：1 条件、3 body、4 退出。
        assert_branch(&function, 0, 1, 2);
        assert_branch(&function, 1, 3, 4);
        assert_branch(&function, 3, 6, 7);
        assert_jump(&function, 6, 4);
        assert_jump(&function, 7, 1);
        assert_jump(&function, 8, 5);
        assert_jump(&function, 9, 5);
        assert_jump(&function, 5, 1);
        assert_jump(&function, 4, 0);
        assert_eq!(return_block(&function).id.index, 2);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn break后的赋值和if保留在新续接块() {
        let source = "\
定义 函数 f(任意 x)
当 x 循环
跳出
x = 1
如果 x 那么
x = 2
结束
结束
返回 x
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        assert_eq!(function.blocks.len(), 6, "{function:#?}");
        assert_jump(&function, 1, 2);
        assert!(function.blocks[1].instructions.is_empty());

        let stores_after_break: Vec<_> = function
            .blocks
            .iter()
            .skip(3)
            .flat_map(|block| &block.instructions)
            .filter(|instruction| matches!(instruction.kind, MirInstructionKind::Store { .. }))
            .collect();
        assert_eq!(
            stores_after_break.len(),
            2,
            "两条赋值均须保留：{function:#?}"
        );
        assert_branch(&function, 3, 5, 4);
        assert_jump(&function, 5, 4);
        assert_jump(&function, 4, 0);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 数组foreach生成计数phi长度条件和真实迭代声明() {
        let source = "\
定义 函数 f(任意 xs)
    变量 合计 = 0
    遍历 xs 中的 项 序号
        合计 = 合计 加 项 加 序号
    结束
    返回 合计
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();

        assert_jump(&function, 0, 1);
        assert_branch(&function, 1, 2, 4);
        assert_jump(&function, 2, 3);
        assert_jump(&function, 3, 1);

        let condition = &function.blocks[1].instructions;
        let MirInstructionKind::Phi { inputs } = &condition[0].kind else {
            panic!("条件块首条应为计数 Phi：{function:#?}");
        };
        assert_eq!(inputs.len(), 2);
        let initial = function.blocks[0]
            .instructions
            .iter()
            .rfind(|instruction| {
                matches!(
                    instruction.kind,
                    MirInstructionKind::Constant(MirConstant::Int(0))
                )
            })
            .unwrap()
            .result
            .unwrap();
        let next = function.blocks[3].instructions[1].result.unwrap();
        assert_eq!(inputs[0].block.index, 0);
        assert_eq!(inputs[0].value, initial);
        assert_eq!(inputs[1].block.index, 3);
        assert_eq!(inputs[1].value, next);

        let counter = condition[0].result.unwrap();
        let MirInstructionKind::ArrayLen { target: array } = condition[1].kind else {
            panic!("长度条件前应有 ArrayLen：{function:#?}");
        };
        let iterable_value = function.blocks[0]
            .instructions
            .iter()
            .find(|instruction| matches!(instruction.kind, MirInstructionKind::Load { .. }))
            .unwrap()
            .result
            .unwrap();
        assert_eq!(array, iterable_value, "iterable 只求值一次并复用 ValueId");
        let MirInstructionKind::Binary {
            op,
            left,
            right: len,
        } = &condition[2].kind
        else {
            panic!("应生成小于条件：{function:#?}");
        };
        assert_eq!(op, "小于");
        assert_eq!(*left, counter);
        assert_eq!(*len, condition[1].result.unwrap());
        let MirTerminator::Branch {
            condition: branch, ..
        } = function.blocks[1].terminator.as_ref().unwrap()
        else {
            unreachable!()
        };
        assert_eq!(*branch, condition[2].result.unwrap());

        let body = &function.blocks[2].instructions;
        let MirInstructionKind::IterGet {
            target: item_array,
            index: item_index,
            role: first_role,
        } = body[0].kind
        else {
            panic!("body 首条应为 IterGet：{function:#?}");
        };
        assert_eq!(first_role, MirIterRole::FirstKey);
        assert_eq!(item_array, array);
        assert_eq!(item_index, counter);
        let MirInstructionKind::Declare {
            declaration: element_decl,
            binding: element_binding,
            value: item,
        } = body[1].kind
        else {
            panic!("第二条应为元素 Declare：{function:#?}");
        };
        assert_eq!(item, body[0].result.unwrap());
        let element = analysis.declaration(element_decl).unwrap();
        assert_eq!(element.name, "项");
        assert_eq!(element.kind, BindingKind::ForElement);
        assert_eq!(element.binding, Some(element_binding));
        let MirInstructionKind::IterGet {
            target: second_array,
            index: second_index,
            role: second_role,
        } = body[2].kind
        else {
            panic!("第三条应为 Second IterGet：{function:#?}");
        };
        assert_eq!(second_array, array);
        assert_eq!(second_index, counter);
        assert_eq!(second_role, MirIterRole::Second);
        let MirInstructionKind::Declare {
            declaration: index_decl,
            binding: index_binding,
            value: index_value,
        } = body[3].kind
        else {
            panic!("第四条应为第二变量 Declare：{function:#?}");
        };
        assert_eq!(index_value, body[2].result.unwrap());
        let index = analysis.declaration(index_decl).unwrap();
        assert_eq!(index.name, "序号");
        assert_eq!(index.kind, BindingKind::ForIndex);
        assert_eq!(index.binding, Some(index_binding));

        let MirInstructionKind::Binary { op, left, right } =
            &function.blocks[3].instructions[1].kind
        else {
            panic!("increment 应为加一：{function:#?}");
        };
        assert_eq!(op, "加");
        assert_eq!(*left, counter);
        assert_eq!(*right, function.blocks[3].instructions[0].result.unwrap());
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 单变量foreach只发firstvalue且不发second() {
        let source = "\
定义 函数 f()
    变量 合计 = 0
    遍历 {\"a\": 1, \"b\": 2} 中的 值
        合计 = 合计 加 值
    结束
    返回 合计
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let iterations: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| block.instructions.iter())
            .filter_map(|instruction| match &instruction.kind {
                MirInstructionKind::IterGet { role, .. } => Some(*role),
                _ => None,
            })
            .collect();
        assert_eq!(iterations, vec![MirIterRole::FirstValue]);
        assert!(!function.blocks.iter().any(|block| {
            block
                .instructions
                .iter()
                .any(|instruction| matches!(instruction.kind, MirInstructionKind::IndexGet { .. }))
        }));
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn foreach迭代身份缺失歧义和无绑定明确拒绝() {
        let source = "\
定义 函数 f(任意 xs)
    遍历 xs 中的 项 序号
        返回 项 加 序号
    结束
    返回 0
结束
";
        let (program, analysis) = fixture(source);
        let element = analysis
            .declarations
            .iter()
            .find(|declaration| declaration.kind == BindingKind::ForElement)
            .unwrap()
            .clone();
        let index = analysis
            .declarations
            .iter()
            .find(|declaration| declaration.kind == BindingKind::ForIndex)
            .unwrap()
            .clone();

        let mut missing = analysis.clone();
        missing
            .declarations
            .retain(|declaration| declaration.id != element.id);
        let error = lower_first(&program, &missing).unwrap_err().to_string();
        assert!(error.contains("找不到 项"), "{error}");

        let mut ambiguous = analysis.clone();
        ambiguous.declarations.push(element);
        let error = lower_first(&program, &ambiguous).unwrap_err().to_string();
        assert!(error.contains("匹配多个 ForElement"), "{error}");

        let mut no_binding = analysis.clone();
        no_binding
            .declarations
            .iter_mut()
            .find(|declaration| declaration.id == index.id)
            .unwrap()
            .binding = None;
        let error = lower_first(&program, &no_binding).unwrap_err().to_string();
        assert!(
            error.contains("序号 的声明") && error.contains("没有 BindingId"),
            "{error}"
        );
    }

    #[test]
    fn foreach的continue递增break退出且return保留终止符() {
        let source = "\
定义 函数 f(任意 xs)
    遍历 xs 中的 项
        如果 项 等于 1 那么
            继续
        结束
        如果 项 等于 2 那么
            跳出
        结束
        如果 项 等于 3 那么
            返回 项
        结束
    结束
    返回 0
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let condition = function
            .blocks
            .iter()
            .find(|block| {
                block.instructions.iter().any(|instruction| {
                    matches!(instruction.kind, MirInstructionKind::ArrayLen { .. })
                })
            })
            .unwrap();
        let MirInstructionKind::Phi { inputs } = &condition.instructions[0].kind else {
            panic!("循环条件首条应为 Phi");
        };
        let increment = inputs[1].block;
        let MirTerminator::Branch { else_block, .. } = condition.terminator.as_ref().unwrap()
        else {
            panic!("循环条件应为 Branch");
        };
        let exit = *else_block;
        let mut continue_target = None;
        let mut break_target = None;
        for block in &function.blocks {
            let Some(MirTerminator::Jump { target, pos }) = &block.terminator else {
                continue;
            };
            match pos.line {
                4 => continue_target = Some(*target),
                7 => break_target = Some(*target),
                _ => {}
            }
        }
        assert_eq!(continue_target, Some(increment));
        assert_eq!(break_target, Some(exit));
        assert_eq!(return_blocks(&function).len(), 2);
        assert!(return_blocks(&function).iter().any(|block| block.id != exit
            && matches!(block.terminator, Some(MirTerminator::Return { .. }))));
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn times生成计数phi退出分支与递减回边并通过验证() {
        let source = "\
定义 函数 f(任意 上限)
    变量 和 = 0
    重复 上限 加 1 次
        和 = 和 加 1
    结束
    返回 和
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();

        assert_jump(&function, 0, 1);
        assert_branch(&function, 1, 4, 2);
        assert_jump(&function, 2, 3);
        assert_jump(&function, 3, 1);

        let MirInstructionKind::Phi { inputs } = &function.blocks[1].instructions[0].kind else {
            panic!("条件块首条指令应为计数 Phi：{function:#?}");
        };
        let initial = function.blocks[0]
            .instructions
            .last()
            .unwrap()
            .result
            .unwrap();
        let next = function.blocks[3].instructions[1].result.unwrap();
        assert_eq!(inputs.len(), 2, "{inputs:#?}");
        assert_eq!(
            (inputs[0].block.index, inputs[0].value.index),
            (0, initial.index)
        );
        assert_eq!(
            (inputs[1].block.index, inputs[1].value.index),
            (3, next.index)
        );
        assert_eq!(
            function.blocks[1].instructions[1].kind,
            MirInstructionKind::Constant(MirConstant::Int(0))
        );
        let MirInstructionKind::Binary { op, left, right } =
            &function.blocks[1].instructions[2].kind
        else {
            panic!("退出判断应为 Binary：{function:#?}");
        };
        assert_eq!(op, "小于等于");
        assert_eq!(*left, function.blocks[1].instructions[0].result.unwrap());
        assert_eq!(*right, function.blocks[1].instructions[1].result.unwrap());
        let MirInstructionKind::Binary { op, left, right } =
            &function.blocks[3].instructions[1].kind
        else {
            panic!("递减应为 Binary：{function:#?}");
        };
        assert_eq!(op, "减");
        assert_eq!(*left, function.blocks[1].instructions[0].result.unwrap());
        assert_eq!(*right, function.blocks[3].instructions[0].result.unwrap());

        let return_block = return_block(&function).id;
        assert_eq!(return_block.index, 4);
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn times的continue进入递减且break进入退出并保留后续语句() {
        let source = "\
定义 函数 f(任意 x)
    重复 5 次
        如果 x 等于 2 那么
            继续
            x = -1
        结束
        如果 x 大于 4 那么
            跳出
            x = -2
        结束
    结束
    返回 x
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();

        let mut continue_target = None;
        let mut break_target = None;
        let mut continuation_stores = 0;
        for block in &function.blocks {
            match block.terminator.as_ref().unwrap() {
                MirTerminator::Jump { target, pos } if pos.line == 4 => {
                    continue_target = Some(target.index);
                }
                MirTerminator::Jump { target, pos } if pos.line == 8 => {
                    break_target = Some(target.index);
                }
                _ => {}
            }
            if block.instructions.iter().any(|instruction| {
                matches!(instruction.kind, MirInstructionKind::Store { .. })
                    && instruction.pos.line == 5
            }) || block.instructions.iter().any(|instruction| {
                matches!(instruction.kind, MirInstructionKind::Store { .. })
                    && instruction.pos.line == 9
            }) {
                continuation_stores += 1;
            }
        }
        assert_eq!(
            continue_target,
            Some(3),
            "Continue 必须先到 decrement：{function:#?}"
        );
        assert_eq!(
            break_target,
            Some(4),
            "Break 必须直接到 exit：{function:#?}"
        );
        assert_eq!(continuation_stores, 2, "跳转后的两条赋值都须保留");
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn times与while混合嵌套使用各自最内层目标() {
        let source = "\
定义 函数 f(任意 x)
    重复 2 次
        当 x 循环
            如果 x 那么
                继续
            结束
        结束
        继续
    结束
    返回 x
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();

        // 外层 Times：condition=1、body=2、decrement=3、exit=4。
        // While 直接复用 body=2 作为条件起点，其 body=5、exit=6。
        assert_branch(&function, 2, 5, 6);
        assert_jump(&function, 7, 2);
        assert_jump(&function, 6, 3);
        assert_jump(&function, 3, 1);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn times保留零和非正次数表达式且短路初值来自实际结束块() {
        for count in ["0", "x 减 100"] {
            let source = format!(
                "\
定义 函数 f(任意 x)
    重复 {count} 次
        x = x 加 1
    结束
结束
"
            );
            let (program, analysis) = fixture(&source);
            let function = lower_first(&program, &analysis).unwrap();
            let condition_phi = function
                .blocks
                .iter()
                .find(|block| {
                    matches!(
                        block
                            .instructions
                            .first()
                            .map(|instruction| &instruction.kind),
                        Some(MirInstructionKind::Phi { .. })
                    )
                })
                .unwrap();
            let MirInstructionKind::Phi { inputs } = &condition_phi.instructions[0].kind else {
                unreachable!();
            };
            assert_eq!(
                inputs.len(),
                2,
                "次数 {count} 仍保留初值与回边：{function:#?}"
            );
            assert_eq!(condition_phi.terminator.as_ref().unwrap().pos().line, 2);
            validate_module(&module_with(function, analysis)).unwrap();
        }

        let source = "\
定义 函数 f(任意 x, 任意 y)
    重复 x 且 y 次
        如果 x 且 y 那么
            x = 1
        结束
    结束
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let count_merge = function
            .blocks
            .iter()
            .find(|block| {
                block.instructions.iter().any(|instruction| {
                matches!(instruction.kind, MirInstructionKind::Phi { .. })
            }) && block.terminator.as_ref().is_some_and(|terminator| {
                matches!(terminator, MirTerminator::Jump { target, .. } if target.index == 4)
            })
            })
            .expect("次数短路汇合块应 Jump 到 Times condition");
        let condition = &function.blocks[4];
        let MirInstructionKind::Phi { inputs } = &condition.instructions[0].kind else {
            panic!("块 4 应为 Times condition：{function:#?}");
        };
        assert_eq!(inputs[0].block, count_merge.id);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 分支返回保留各返回值且开放汇合块只补隐式nil() {
        let source = "\
定义 函数 f(任意 x)
    如果 x 那么
        返回
    否则如果 x 那么
        返回 2
    否则
        返回 3
    结束
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let returns = return_blocks(&function);
        assert_eq!(
            returns.len(),
            4,
            "三个显式 Return 加一个隐式 Nil：{function:#?}"
        );

        let mut ints = Vec::new();
        let mut nils = 0;
        for block in returns {
            let MirTerminator::Return { values, .. } = block.terminator.as_ref().unwrap() else {
                unreachable!();
            };
            assert_eq!(values.len(), 1);
            let value = values[0];
            let instruction = block
                .instructions
                .iter()
                .find(|instruction| instruction.result == Some(value))
                .expect("返回值应在同块定义");
            match instruction.kind {
                MirInstructionKind::Constant(MirConstant::Int(number)) => ints.push(number),
                MirInstructionKind::Constant(MirConstant::Nil) => nils += 1,
                ref other => panic!("预期 Int/Nil，实际 {other:?}"),
            }
        }
        ints.sort_unstable();
        assert_eq!(ints, vec![2, 3]);
        assert_eq!(nils, 2, "空 Return 与汇合块隐式 Return 均为 Nil");
        assert_eq!(function.blocks[1].id.index, 1);
        assert!(matches!(
            function.blocks[1].terminator,
            Some(MirTerminator::Return { .. })
        ));
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 顶层return后的语句进入新块且不覆盖原返回() {
        let source = "\
定义 函数 f(任意 x)
    返回 1
    x = 2
    返回 x
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let returns = return_blocks(&function);
        assert_eq!(returns.len(), 2, "{function:#?}");
        assert_eq!(returns[0].id.index, 0);
        assert_eq!(returns[1].id.index, 1);
        assert!(returns[1]
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.kind, MirInstructionKind::Store { .. })));
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 三种循环中的return不被正常回边覆盖() {
        let cases = [
            (
                "定义 函数 f(任意 x)\n当 x 循环\n返回 x\n结束\n返回 0\n结束\n",
                1,
                0,
            ),
            (
                "定义 函数 f(任意 x)\n重复\n返回 x\n直到 x\n结束\n返回 0\n结束\n",
                1,
                1,
            ),
            (
                "定义 函数 f(任意 x)\n重复 3 次\n返回 x\n结束\n返回 0\n结束\n",
                2,
                2,
            ),
            (
                "定义 函数 f(任意 x)\n重复 2 次\n当 x 循环\n返回 x\n结束\n结束\n返回 0\n结束\n",
                5,
                3,
            ),
        ];
        for (source, return_block_index, jump_count) in cases {
            let (program, analysis) = fixture(source);
            let function = lower_first(&program, &analysis).unwrap();
            let returns = return_blocks(&function);
            assert_eq!(returns.len(), 2, "{source}\n{function:#?}");
            assert!(
                returns
                    .iter()
                    .any(|block| block.id.index == return_block_index),
                "缺少位于块 {return_block_index} 的循环 Return：{function:#?}"
            );
            assert!(matches!(
                returns[0].terminator,
                Some(MirTerminator::Return { .. })
            ));

            let jumps = function
                .blocks
                .iter()
                .filter(|block| matches!(block.terminator, Some(MirTerminator::Jump { .. })))
                .count();
            assert_eq!(jumps, jump_count, "{function:#?}");
            assert_eq!(lower_first(&program, &analysis).unwrap(), function);
            validate_module(&module_with(function, analysis)).unwrap();
        }
    }

    #[test]
    fn 循环return后的赋值保留在continuation并生成正常边() {
        let source = "\
定义 函数 f(任意 x)
    重复 3 次
        返回 x
        x = x 加 1
    结束
    返回 x
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let returns = return_blocks(&function);
        assert_eq!(returns.len(), 2, "{function:#?}");
        let block = function
            .blocks
            .iter()
            .find(|block| {
                block
                    .instructions
                    .iter()
                    .any(|instruction| matches!(instruction.kind, MirInstructionKind::Store { .. }))
            })
            .expect("Return 后的赋值应位于独立 continuation");
        let MirTerminator::Jump { target, .. } = block.terminator.as_ref().unwrap() else {
            panic!("continuation 应正常前往 decrement：{function:#?}");
        };
        assert_eq!(target.index, 3);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 直接调用保留目标并支持递归且按源码降低实参() {
        let source = "\
定义 函数 g(任意 x, 任意 y)
    返回 x 加 y
结束
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0
    结束
    返回 g(n, f(n 减 1))
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_straight_line_function(&program, &analysis, 1, FUNCTION).unwrap();
        validate_module(&module_with(function.clone(), analysis.clone())).unwrap();
        let calls: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter_map(|instruction| match &instruction.kind {
                MirInstructionKind::Call {
                    reference,
                    target,
                    args,
                } => Some((reference, target, args)),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 2, "{function:#?}");
        for (reference, target, args) in calls {
            let target = target.expect("合格调用应有直接目标");
            let declaration = analysis.declaration(target).unwrap();
            assert_eq!(declaration.kind, BindingKind::RootFunction);
            let Resolution::Resolved {
                binding,
                access: Access::Call,
                ..
            } = &analysis
                .references
                .iter()
                .find(|record| record.id == *reference)
                .unwrap()
                .resolution
            else {
                panic!("应为 Resolved Call");
            };
            assert_eq!(declaration.binding, Some(*binding));
            if declaration.name == "g" {
                assert_eq!(args.len(), 2);
            } else {
                assert_eq!(declaration.name, "f");
                assert_eq!(args.len(), 1);
            }
        }
    }

    #[test]
    fn 数组和下标赋值保持target_index_value顺序且target只求值一次() {
        let source = "\
定义 函数 f(任意 i, 任意 v)
    变量 a = [10, 20, v]
    a[i] = v 加 1
    返回 a[i]
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = &function.blocks[0].instructions;
        let array_position = instructions
            .iter()
            .position(|instruction| {
                matches!(instruction.kind, MirInstructionKind::ArrayLiteral { .. })
            })
            .unwrap();
        let set_position = instructions
            .iter()
            .position(|instruction| matches!(instruction.kind, MirInstructionKind::IndexSet { .. }))
            .unwrap();
        let get_position = instructions
            .iter()
            .position(|instruction| matches!(instruction.kind, MirInstructionKind::IndexGet { .. }))
            .unwrap();
        assert!(array_position < set_position && set_position < get_position);

        let MirInstructionKind::ArrayLiteral { elements } = &instructions[array_position].kind
        else {
            unreachable!()
        };
        assert_eq!(elements.len(), 3);
        assert!(instructions[..array_position]
            .iter()
            .any(|instruction| matches!(instruction.kind, MirInstructionKind::Load { .. })));

        let set = &instructions[set_position];
        let MirInstructionKind::IndexSet {
            target,
            index,
            value,
        } = &set.kind
        else {
            unreachable!()
        };
        assert!(set.result.is_none());
        let target_position = instructions
            .iter()
            .position(|instruction| instruction.result == Some(*target))
            .unwrap();
        assert!(matches!(
            instructions[target_position].kind,
            MirInstructionKind::Load { .. }
        ));
        let index_position = instructions
            .iter()
            .position(|instruction| instruction.result == Some(*index))
            .unwrap();
        assert!(matches!(
            instructions[index_position].kind,
            MirInstructionKind::Load { .. }
        ));
        let value_position = instructions
            .iter()
            .position(|instruction| instruction.result == Some(*value))
            .unwrap();
        assert!(target_position < index_position && index_position < value_position);
        assert!(value_position < set_position);
        let value_instruction = &instructions[value_position];
        let MirInstructionKind::Binary { left, .. } = &value_instruction.kind else {
            panic!("右值应为 v 加 1：{function:#?}");
        };
        assert!(instructions
            .iter()
            .any(|instruction| instruction.result == Some(*left)));

        let a_loads = instructions[..set_position]
            .iter()
            .filter(|instruction| instruction.result == Some(*target))
            .count();
        assert_eq!(a_loads, 1, "IndexSet 的 target 不得重复降低");
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();

        let source = "定义 函数 f()\n变量 a = []\n返回 a\n结束\n";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        assert!(function.blocks[0].instructions.iter().any(|instruction| {
            matches!(
                &instruction.kind,
                MirInstructionKind::ArrayLiteral { elements } if elements.is_empty()
            )
        }));
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 字典按每对key_value顺序降级并验证() {
        let source = "定义 函数 f(任意 k)\n返回 {\"a\": 1, k: 2 加 3, 真: [4]}\n结束\n";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let block = &function.blocks[0];
        let dict_position = block
            .instructions
            .iter()
            .position(|instruction| {
                matches!(instruction.kind, MirInstructionKind::DictLiteral { .. })
            })
            .unwrap();
        let dict = &block.instructions[dict_position];
        let MirInstructionKind::DictLiteral { entries } = &dict.kind else {
            unreachable!()
        };
        assert_eq!(entries.len(), 3);
        assert!(dict.result.is_some());
        let mut previous = None;
        for entry in entries {
            for value in [entry.key, entry.value] {
                let position = block
                    .instructions
                    .iter()
                    .position(|instruction| instruction.result == Some(value))
                    .unwrap();
                assert!(position < dict_position);
                if let Some(previous) = previous {
                    assert!(previous < position, "key/value 必须按源码顺序定义");
                }
                previous = Some(position);
            }
        }
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();

        let source = "定义 函数 f()\n返回 {}\n结束\n";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        assert!(function.blocks[0].instructions.iter().any(|instruction| {
            matches!(
                &instruction.kind,
                MirInstructionKind::DictLiteral { entries } if entries.is_empty()
            )
        }));
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 字典spread多余key和非展开缺失key明确拒绝() {
        let (mut program, analysis) = fixture("定义 函数 f(任意 x)\n返回 {\"a\": 1}\n结束\n");
        {
            let HirStmt::Return(values, _) = &mut program.functions[0].body[0] else {
                unreachable!()
            };
            let HirExpr::Dict { pairs, .. } = &mut values[0] else {
                unreachable!()
            };
            pairs[0].spread = true;
        }
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("不得包含 key"), "{error}");

        let HirStmt::Return(values, _) = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        let HirExpr::Dict { pairs, .. } = &mut values[0] else {
            unreachable!()
        };
        pairs[0].key = None;
        pairs[0].spread = false;
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("缺少 key"), "{error}");
    }

    #[test]
    fn 数组spread按序合并() {
        let (program, analysis) = fixture("定义 函数 f(任意 x)\n返回 [1, ...x, 2]\n结束\n");
        let function = lower_first(&program, &analysis).unwrap();
        let kinds: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .map(|instruction| &instruction.kind)
            .collect();
        let concats = kinds
            .iter()
            .filter(|kind| matches!(kind, MirInstructionKind::ArrayConcat { .. }))
            .count();
        assert_eq!(concats, 3, "{function:#?}");
        assert!(kinds.iter().any(|kind| matches!(
            kind,
            MirInstructionKind::ArrayLiteral { elements } if elements.len() == 1
        )));
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 基本类型判断映射一次求值并拒绝复杂目标() {
        for (name, expected) in [
            ("整数", MirPrimitiveType::Integer),
            ("小数", MirPrimitiveType::Float),
            ("字符串", MirPrimitiveType::String),
            ("布尔", MirPrimitiveType::Boolean),
            ("字节", MirPrimitiveType::Byte),
            ("字符", MirPrimitiveType::Char),
            ("数组", MirPrimitiveType::Array),
            ("字典", MirPrimitiveType::Dict),
        ] {
            let source = format!("定义 函数 f(任意 x)\n返回 x 是 {name}\n结束\n");
            let (program, analysis) = fixture(&source);
            let function = lower_first(&program, &analysis).unwrap();
            let tests: Vec<_> = function
                .blocks
                .iter()
                .flat_map(|block| block.instructions.iter())
                .filter_map(|instruction| match instruction.kind {
                    MirInstructionKind::TypeTest { target, .. } => Some(target),
                    _ => None,
                })
                .collect();
            assert_eq!(tests, vec![expected]);
            assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        }

        let source = "定义 函数 f()\n返回 pair() 是 整数\n结束\n定义 函数 pair()\n返回 1\n结束\n";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = &function.blocks[0].instructions;
        assert!(matches!(
            instructions[0].kind,
            MirInstructionKind::Call { .. }
        ));
        assert!(matches!(
            instructions[1].kind,
            MirInstructionKind::TypeTest {
                operand,
                target: MirPrimitiveType::Integer
            } if operand == instructions[0].result.unwrap()
        ));
        assert_eq!(instructions.len(), 2, "不应重复降低 Call：{function:#?}");

        for target in [
            "状态",
            "模型名",
            "接口名",
            "空",
            "错误",
            "指针",
            "句柄",
            "未知",
        ] {
            let source = format!("定义 函数 f(任意 x)\n返回 x 是 {target}\n结束\n");
            assert_rejected(&source, "TypeTest 仅支持八种基本类型");
        }
    }

    #[test]
    fn 固定根函数调用保留spread顺序并拒绝其他目标() {
        let source = "\
定义 函数 f(任意 xs)
    返回 g(0, ...xs, 3, ...[4])
结束
定义 函数 g(任意 a, 任意... rest)
    返回 a
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let call = function
            .blocks
            .iter()
            .flat_map(|block| block.instructions.iter())
            .find_map(|instruction| match &instruction.kind {
                MirInstructionKind::Call { args, target, .. } => {
                    assert!(target.is_some());
                    Some(args)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(call.len(), 4, "{function:#?}");
        let snapshot_count = function
            .blocks
            .iter()
            .flat_map(|block| block.instructions.iter())
            .filter(|instruction| {
                matches!(instruction.kind, MirInstructionKind::ArrayConcat { .. })
            })
            .count();
        assert_eq!(snapshot_count, 2, "两个 Spread 都须即时快照：{function:#?}");
        assert_eq!(
            call.iter().map(|arg| arg.spread).collect::<Vec<_>>(),
            vec![false, true, false, true]
        );
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();

        assert_rejected(
            "定义 函数 f(任意 xs)\n返回 截断(...xs)\n结束\n定义 原生(\"trunc\") 函数 截断(任意 x)\n返回 空\n结束\n",
            "NativeAlias 调用的展开实参尚未支持",
        );
        assert_rejected(
            "定义 函数 f(任意 xs)\n返回 未知(...xs)\n结束\n",
            "仅支持同模块根函数直接调用",
        );
    }

    #[test]
    fn 数组切片保留可选边界和求值顺序() {
        let (program, analysis) =
            fixture("定义 函数 f(任意 xs)\n返回 [xs[1:3], xs[1:], xs[:3], xs[:]]\n结束\n");
        let function = lower_first(&program, &analysis).unwrap();
        let slices: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| block.instructions.iter())
            .filter_map(|instruction| match &instruction.kind {
                MirInstructionKind::ArraySlice { target, low, high } => {
                    Some((*target, *low, *high))
                }
                _ => None,
            })
            .collect();
        assert_eq!(slices.len(), 4, "{function:#?}");
        let expected = [(true, true), (true, false), (false, true), (false, false)];
        for ((_, low, high), (has_low, has_high)) in slices.iter().zip(expected) {
            assert_eq!(low.is_some(), has_low);
            assert_eq!(high.is_some(), has_high);
        }
        let (target, low, high) = slices[0];
        assert!(target.index < low.unwrap().index);
        assert!(low.unwrap().index < high.unwrap().index);
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 八种基本固定参数保留类型并拒绝其他签名() {
        for type_name in [
            "整数",
            "小数",
            "字符串",
            "布尔",
            "数组",
            "字典",
            "字节",
            "字符",
        ] {
            let source = format!("定义 函数 f({type_name} x)\n返回 x\n结束\n");
            let (program, analysis) = fixture(&source);
            let function = lower_first(&program, &analysis).unwrap();
            assert_eq!(function.params[0].type_name, type_name);
            assert!(!function.params[0].variadic);
            assert_eq!(lower_first(&program, &analysis).unwrap(), function);
            validate_module(&module_with(function, analysis)).unwrap();
        }

        let (program, analysis) = fixture("定义 函数 f(空 x)\n返回 x\n结束\n");
        let function = lower_first(&program, &analysis).unwrap();
        assert_eq!(function.params[0].type_name, "空");

        for type_name in ["状态", "错误"] {
            assert_rejected(
                &format!("定义 函数 f({type_name} x)\n返回 0\n结束\n"),
                "基本运行时检查白名单",
            );
        }

        let (mut program, analysis) = fixture("定义 函数 f(整数 x)\n返回 x\n结束\n");
        program.functions[0].params[0].type_name = "整数|字符串".to_string();
        let error = lower_first(&program, &analysis).unwrap_err();
        assert!(error.to_string().contains("基本运行时检查白名单"));
    }

    #[test]
    fn 基本返回类型列表保留并拒绝不支持项或数量不符() {
        for type_name in [
            "整数",
            "小数",
            "字符串",
            "布尔",
            "数组",
            "字典",
            "字节",
            "字符",
            "空",
        ] {
            let source = format!("定义 函数 f(任意 x) -> {type_name}\n返回 x\n结束\n");
            let (program, analysis) = fixture(&source);
            let function = lower_first(&program, &analysis).unwrap();
            assert_eq!(function.return_types, vec![type_name]);
            validate_module(&module_with(function.clone(), analysis.clone())).unwrap();
            assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        }

        let (program, analysis) =
            fixture("定义 函数 f() -> (整数, 字符串, 字节)\n返回 1, \"ok\", 2\n结束\n");
        let function = lower_first(&program, &analysis).unwrap();
        assert_eq!(function.return_types, vec!["整数", "字符串", "字节"]);
        validate_module(&module_with(function, analysis)).unwrap();

        for return_types in [
            vec!["状态".to_string()],
            vec!["错误".to_string()],
            vec!["整数".to_string(), "状态".to_string()],
            vec!["整数".to_string(), "错误".to_string()],
        ] {
            let (mut program, analysis) = fixture("定义 函数 f(任意 x)\n返回 x\n结束\n");
            program.functions[0].return_types = return_types;
            let error = lower_first(&program, &analysis).unwrap_err();
            assert!(
                error.to_string().contains("基本运行时检查白名单"),
                "{error}"
            );
        }

        for (source, return_types, expected) in [
            (
                "定义 函数 f(任意 x)\n返回 x, 1\n结束\n",
                vec!["整数".to_string()],
                "恰好提供 1 个值，实际为 2 个",
            ),
            (
                "定义 函数 f() -> (整数, 字符串)\n返回 1\n结束\n",
                vec!["整数".to_string(), "字符串".to_string()],
                "恰好提供 2 个值，实际为 1 个",
            ),
            (
                "定义 函数 f() -> 整数\n返回 1, 2, 3\n结束\n",
                vec!["整数".to_string()],
                "恰好提供 1 个值，实际为 3 个",
            ),
        ] {
            let (mut program, analysis) = fixture(source);
            program.functions[0].return_types = return_types;
            let error = lower_first(&program, &analysis).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }

        assert_rejected(
            "定义 函数 f() -> (整数, 字符串)\n返回 g()\n结束\n定义 函数 g() -> (整数, 字符串)\n返回 1, \"ok\"\n结束\n",
            "恰好提供 2 个值，实际为 1 个",
        );
    }

    #[test]
    fn 未类型化末尾variadic保留元数据并拒绝畸形签名() {
        let (mut program, analysis) =
            fixture("定义 函数 f(任意 首项，任意... 其余)\n返回 其余\n结束\n");
        let function = lower_first(&program, &analysis).unwrap();
        assert_eq!(function.params.len(), 2);
        assert!(!function.params[0].variadic);
        assert!(function.params[1].variadic);
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis.clone())).unwrap();

        program.functions[0].params[0].variadic = true;
        let error = lower_first(&program, &analysis).unwrap_err();
        assert!(error.to_string().contains("只有最后一个参数"), "{error}");

        let (program, analysis) =
            fixture("定义 函数 f(任意 首项，整数... 其余)\n返回 其余\n结束\n");
        let typed = lower_first(&program, &analysis).unwrap();
        assert_eq!(typed.params[1].type_name, "整数");
        assert!(typed.params[1].variadic);
        validate_module(&module_with(typed, analysis.clone())).unwrap();

        let (mut union_program, union_analysis) =
            fixture("定义 函数 f(整数... xs)\n返回 xs\n结束\n");
        union_program.functions[0].params[0].type_name = "整数|字符串".to_string();
        let error = lower_first(&union_program, &union_analysis).unwrap_err();
        assert!(
            error.to_string().contains("基本运行时检查白名单"),
            "{error}"
        );

        assert_rejected(
            "定义 函数 f(状态... 数)\n返回 0\n结束\n",
            "基本运行时检查白名单",
        );
    }

    #[test]
    fn 基本类型转换映射一次求值并拒绝复杂目标() {
        for (name, expected) in [
            ("整数", MirPrimitiveType::Integer),
            ("小数", MirPrimitiveType::Float),
            ("字符串", MirPrimitiveType::String),
            ("布尔", MirPrimitiveType::Boolean),
            ("字节", MirPrimitiveType::Byte),
            ("字符", MirPrimitiveType::Char),
            ("数组", MirPrimitiveType::Array),
            ("字典", MirPrimitiveType::Dict),
        ] {
            let source = format!("定义 函数 f(任意 x)\n返回 x 转为 {name}\n结束\n");
            let (program, analysis) = fixture(&source);
            let function = lower_first(&program, &analysis).unwrap();
            let casts: Vec<_> = function
                .blocks
                .iter()
                .flat_map(|block| block.instructions.iter())
                .filter_map(|instruction| match instruction.kind {
                    MirInstructionKind::TypeCast { target, .. } => Some(target),
                    _ => None,
                })
                .collect();
            assert_eq!(casts, vec![expected]);
            assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        }

        let source =
            "定义 函数 f()\n返回 pair() 转为 整数\n结束\n定义 函数 pair()\n返回 \"42\"\n结束\n";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = &function.blocks[0].instructions;
        assert!(matches!(
            instructions[0].kind,
            MirInstructionKind::Call { .. }
        ));
        assert!(matches!(
            instructions[1].kind,
            MirInstructionKind::TypeCast {
                operand,
                target: MirPrimitiveType::Integer
            } if operand == instructions[0].result.unwrap()
        ));
        assert_eq!(instructions.len(), 2, "不应重复降低 Call：{function:#?}");

        for target in [
            "状态",
            "模型名",
            "接口名",
            "空",
            "错误",
            "指针",
            "句柄",
            "未知",
        ] {
            let source = format!("定义 函数 f(任意 x)\n返回 x 转为 {target}\n结束\n");
            assert_rejected(&source, "TypeCast 仅支持八种基本类型");
        }
        assert_rejected(
            "定义 函数 f(任意 x)\n返回 x.member 转为 状态\n结束\n",
            "TypeCast 仅支持八种基本类型",
        );
    }

    #[test]
    fn 插值字符串按交错顺序字符串化并左结合拼接() {
        let source = "定义 函数 f(任意 x)\n返回 \"前${x}中${f()}后\"\n结束\n";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = &function.blocks[0].instructions;
        let kinds: Vec<String> = instructions
            .iter()
            .map(|instruction| match &instruction.kind {
                MirInstructionKind::Constant(MirConstant::Str(text)) => {
                    format!("str:{text}")
                }
                MirInstructionKind::Load { .. } => "load".to_string(),
                MirInstructionKind::Call { .. } => "call".to_string(),
                MirInstructionKind::Stringify { .. } => "stringify".to_string(),
                MirInstructionKind::Binary { op, .. } => format!("binary:{op}"),
                other => panic!("unexpected instruction {other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "str:前",
                "load",
                "stringify",
                "binary:加",
                "str:中",
                "binary:加",
                "call",
                "stringify",
                "binary:加",
                "str:后",
                "binary:加",
            ],
            "{function:#?}"
        );
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();

        let empty_source = "定义 函数 f()\n返回 \"\"\n结束\n";
        let (program, analysis) = fixture(empty_source);
        let empty = lower_first(&program, &analysis).unwrap();
        assert!(empty.blocks[0].instructions.iter().any(|instruction| {
            matches!(
                instruction.kind,
                MirInstructionKind::Constant(MirConstant::Str(ref text)) if text.is_empty()
            )
        }));

        let (mut malformed, analysis) = fixture(source);
        let HirStmt::Return(values, _) = &mut malformed.functions[0].body[0] else {
            unreachable!()
        };
        let HirExpr::InterpStr { parts, .. } = &mut values[0] else {
            unreachable!()
        };
        parts.pop();
        let error = lower_first(&malformed, &analysis).unwrap_err().to_string();
        assert!(error.contains("parts 数量"), "{error}");
    }

    #[test]
    fn 显式native调用保留引用且target为空并确定性降级() {
        let source = "\
定义 原生(\"trunc\") 函数 截断(任意 x)
    返回 空
结束
定义 函数 f(任意 x)
    返回 截断(x 加 1)
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_straight_line_function(&program, &analysis, 1, FUNCTION).unwrap();
        let calls: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter_map(|instruction| match &instruction.kind {
                MirInstructionKind::Call {
                    reference,
                    target,
                    args,
                } => Some((instruction, reference, target, args)),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1, "{function:#?}");
        let (instruction, reference, target, args) = calls[0];
        assert_eq!(*target, None);
        assert_eq!(args.len(), 1);
        let reference_record = analysis
            .references
            .iter()
            .find(|record| record.id == *reference)
            .unwrap();
        let Resolution::NativeAlias { binding, spec } = &reference_record.resolution else {
            panic!("应为 NativeAlias：{reference_record:?}");
        };
        assert_eq!(spec, "trunc");
        let declaration = analysis
            .declarations
            .iter()
            .find(|declaration| declaration.binding == Some(*binding))
            .unwrap();
        assert_eq!(declaration.native_spec.as_deref(), Some("trunc"));
        assert_eq!(declaration.name, "截断");
        assert_eq!(instruction.pos.line, reference_record.pos.line);
        assert_eq!(instruction.pos.column, reference_record.pos.column);
        assert_eq!(
            lower_straight_line_function(&program, &analysis, 1, FUNCTION).unwrap(),
            function
        );
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn native别名契约和声明身份异常均明确拒绝() {
        let source = "\
定义 原生(\"trunc\") 函数 截断(任意 x)
    返回 空
结束
定义 函数 f(任意 x)
    返回 截断(x)
结束
";
        let native_reference = |analysis: &BindingAnalysis| {
            analysis
                .references
                .iter()
                .find(|reference| matches!(reference.resolution, Resolution::NativeAlias { .. }))
                .expect("应有 NativeAlias")
                .clone()
        };

        let (program, mut analysis) = fixture(source);
        let reference = native_reference(&analysis);
        let Resolution::NativeAlias { spec, .. } = &mut analysis
            .references
            .iter_mut()
            .find(|candidate| candidate.id == reference.id)
            .unwrap()
            .resolution
        else {
            unreachable!()
        };
        *spec = "ord".to_string();
        let error = lower_straight_line_function(&program, &analysis, 1, FUNCTION)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("与唯一 native RootFunction 声明不一致"),
            "{error}"
        );

        let (program, mut analysis) = fixture(source);
        let reference = native_reference(&analysis);
        let Resolution::NativeAlias { spec, .. } = &mut analysis
            .references
            .iter_mut()
            .find(|candidate| candidate.id == reference.id)
            .unwrap()
            .resolution
        else {
            unreachable!()
        };
        spec.clear();
        let error = lower_straight_line_function(&program, &analysis, 1, FUNCTION)
            .unwrap_err()
            .to_string();
        assert!(error.contains("契约名为空"), "{error}");

        let (program, mut analysis) = fixture(source);
        let reference = native_reference(&analysis);
        let Resolution::NativeAlias { binding, .. } = &reference.resolution else {
            unreachable!()
        };
        let declaration = analysis
            .declarations
            .iter()
            .find(|declaration| declaration.binding == Some(*binding))
            .unwrap()
            .clone();
        let duplicate_id = fan_hir::DeclarationId {
            index: analysis.declarations.len() as u32,
            ..declaration.id
        };
        let mut duplicate = declaration;
        duplicate.id = duplicate_id;
        analysis.declarations.push(duplicate);
        let error = lower_straight_line_function(&program, &analysis, 1, FUNCTION)
            .unwrap_err()
            .to_string();
        assert!(error.contains("唯一 native RootFunction"), "{error}");

        let (program, mut analysis) = fixture(source);
        let reference = native_reference(&analysis);
        let Resolution::NativeAlias { binding, .. } = &mut analysis
            .references
            .iter_mut()
            .find(|candidate| candidate.id == reference.id)
            .unwrap()
            .resolution
        else {
            unreachable!()
        };
        binding.index += 10_000;
        let error = lower_straight_line_function(&program, &analysis, 1, FUNCTION)
            .unwrap_err()
            .to_string();
        assert!(error.contains("native 绑定"), "{error}");

        let (program, mut analysis) = fixture(source);
        let reference = native_reference(&analysis);
        let Resolution::NativeAlias { binding, .. } = &mut analysis
            .references
            .iter_mut()
            .find(|candidate| candidate.id == reference.id)
            .unwrap()
            .resolution
        else {
            unreachable!()
        };
        binding.module = AnalysisModuleId(99);
        let error = lower_straight_line_function(&program, &analysis, 1, FUNCTION)
            .unwrap_err()
            .to_string();
        assert!(error.contains("native 目标属于其他模块"), "{error}");

        let (program, mut analysis) = fixture(source);
        let reference = native_reference(&analysis);
        analysis
            .references
            .retain(|candidate| candidate.id != reference.id);
        let error = lower_straight_line_function(&program, &analysis, 1, FUNCTION)
            .unwrap_err()
            .to_string();
        assert!(error.contains("找不到 截断 的 Call"), "{error}");

        let (program, mut analysis) = fixture(source);
        analysis.references.push(reference);
        let error = lower_straight_line_function(&program, &analysis, 1, FUNCTION)
            .unwrap_err()
            .to_string();
        assert!(error.contains("匹配多个 Call"), "{error}");

        let (mut program, analysis) = fixture(source);
        program.functions[0]
            .native
            .as_mut()
            .expect("native 声明")
            .spec = "ord".to_string();
        let error = lower_straight_line_function(&program, &analysis, 1, FUNCTION)
            .unwrap_err()
            .to_string();
        assert!(error.contains("不能唯一对应 HIR 顶层函数及契约"), "{error}");
    }

    #[test]
    fn 可重写局部和外部调用均明确拒绝() {
        let cases = [
            (
                "定义 函数 f()\n返回 1\n结束\nf = 2\n定义 函数 g()\n返回 f()\n结束\n",
                "Write/ReadWrite",
            ),
            (
                "定义 函数 f()\n返回 1\n结束\n变量 f = 2\n定义 函数 g()\n返回 f()\n结束\n",
                "唯一的非 native 普通根函数声明",
            ),
            (
                "定义 函数 f(任意 g)\n返回 g(1)\n结束\n",
                "局部或非根词法捕获",
            ),
            (
                "导入 \"工具\" 作为 工具\n定义 函数 f()\n返回 工具.值()\n结束\n",
                "尚未支持表达式：MethodCall",
            ),
            (
                "定义 函数 f(任意 x)\n返回 打印(x)\n结束\n",
                "RuntimeFallback",
            ),
            ("定义 函数 f()\n返回 f\n结束\n", "只支持直接 Call"),
            (
                "定义 函数 f(任意 x)\n返回 f(x)(1)\n结束\n",
                "尚未支持表达式：IndirectCall",
            ),
        ];
        for (source, fragment) in cases {
            let (program, analysis) = fixture(source);
            let errors: Vec<_> = program
                .functions
                .iter()
                .enumerate()
                .filter_map(|(index, _)| {
                    lower_straight_line_function(
                        &program,
                        &analysis,
                        index,
                        MirFunctionId {
                            index: index as u32,
                            ..FUNCTION
                        },
                    )
                    .err()
                })
                .map(|error| error.to_string())
                .collect();
            assert!(
                errors.iter().any(|text| text.contains(fragment)),
                "应在某个函数错误中包含 {fragment:?}：{errors:#?}\n{source}"
            );
        }
    }

    #[test]
    fn switch共享subject并生成逐候选真假边和统一exit() {
        let source = "\
定义 函数 f(任意 x)
    变量 结果 = 0
    判断 g(x)
    为 1、x 加 1 则
        结果 = 10
    其他
        结果 = 20
    结束
    返回 结果
结束
定义 函数 g(任意 x)
    返回 x
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();

        let calls: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter(|instruction| matches!(instruction.kind, MirInstructionKind::Call { .. }))
            .collect();
        assert_eq!(calls.len(), 1, "subject 只能降低一次：{function:#?}");
        let subject = calls[0].result.unwrap();

        let comparisons: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter_map(|instruction| match &instruction.kind {
                MirInstructionKind::Binary { op, left, .. } if op == "等于" => Some(*left),
                _ => None,
            })
            .collect();
        assert_eq!(comparisons, vec![subject, subject], "{function:#?}");

        let branches: Vec<_> = function
            .blocks
            .iter()
            .filter_map(|block| match block.terminator {
                Some(MirTerminator::Branch {
                    then_block,
                    else_block,
                    ..
                }) => Some((then_block, else_block)),
                _ => None,
            })
            .collect();
        assert_eq!(branches.len(), 2, "两个候选各有一个 Branch：{function:#?}");
        assert_eq!(branches[0].0, branches[1].0, "命中后进入同一分支体");
        assert_ne!(branches[0].1, branches[1].1, "每个候选有独立 miss 块");

        let body = function
            .blocks
            .iter()
            .find(|block| block.id == branches[0].0)
            .unwrap();
        let MirTerminator::Jump { target: exit, .. } = body.terminator.as_ref().unwrap() else {
            panic!("普通分支体应 Jump 到 exit：{function:#?}");
        };
        let default_jumps: Vec<_> = function
            .blocks
            .iter()
            .filter_map(|block| match block.terminator {
                Some(MirTerminator::Jump { target, pos }) if pos.line == 6 => Some(target),
                _ => None,
            })
            .collect();
        assert_eq!(default_jumps, vec![*exit], "Default 也应进入同一 exit");

        let exit_block = function
            .blocks
            .iter()
            .find(|block| block.id == *exit)
            .unwrap();
        assert!(exit_block
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.kind, MirInstructionKind::Load { .. })));
        assert!(matches!(
            exit_block.terminator,
            Some(MirTerminator::Return { .. })
        ));
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn switch内return和循环跳转保留外层控制流目标() {
        let source = "\
定义 函数 f(任意 x)
    当 x 大于 0 循环
        x = x 减 1
        判断 x
        为 3 则
            继续
        为 2 则
            跳出
        为 1 则
            返回 7
        其他
            x = 0
        结束
    结束
    返回 0
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let mut continue_target = None;
        let mut break_target = None;
        for block in &function.blocks {
            if let Some(MirTerminator::Jump { target, pos }) = &block.terminator {
                match pos.line {
                    6 => continue_target = Some(*target),
                    8 => break_target = Some(*target),
                    _ => {}
                }
            }
        }
        let continue_target = continue_target.expect("应保留 Continue Jump");
        let break_target = break_target.expect("应保留 Break Jump");
        assert_ne!(continue_target, break_target);
        let condition = function
            .blocks
            .iter()
            .find(|block| block.id == continue_target)
            .unwrap();
        assert!(matches!(
            condition.terminator,
            Some(MirTerminator::Branch { .. })
        ));
        let exit = function
            .blocks
            .iter()
            .find(|block| block.id == break_target)
            .unwrap();
        assert!(matches!(
            exit.terminator,
            Some(MirTerminator::Return { .. })
        ));
        assert_eq!(return_blocks(&function).len(), 2);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 畸形switch在subject降低前明确拒绝() {
        let source = "\
定义 函数 f(任意 x)
    判断 打印(1)
    为 1 则
        x = 2
    其他
        x = 3
    结束
结束
";

        // subject 本身不受支持；以下用例必须先报告 Switch 结构错误，而不是 Call 错误。
        let (mut program, analysis) = fixture(source);
        let HirStmt::Switch { subject, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        *subject = None;
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("缺少匹配对象"), "{error}");

        let (mut program, analysis) = fixture(source);
        let HirStmt::Switch { branches, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        let HirSwitchKind::Match(candidates) = &mut branches[0].kind else {
            unreachable!()
        };
        candidates.clear();
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("至少需要一个候选"), "{error}");

        let (mut program, analysis) = fixture(source);
        let HirStmt::Switch { branches, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        branches.push(branches[1].clone());
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("Default 必须唯一"), "{error}");

        let (mut program, analysis) = fixture(source);
        let HirStmt::Switch { branches, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        branches.swap(0, 1);
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("Default 必须唯一"), "{error}");
    }

    #[test]
    fn 局部复合赋值和update复用引用并区分前缀后缀值() {
        let source = "\
定义 函数 f(任意 x)
    变量 a = x
    a += 2
    a -= 1
    a *= 3
    a /= 2
    变量 旧值 = a++
    变量 新值 = ++a
    返回 旧值 加 新值
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions: Vec<_> = function.blocks[0].instructions.iter().collect();
        let by_value: std::collections::HashMap<_, _> = instructions
            .iter()
            .filter_map(|instruction| instruction.result.map(|value| (value, instruction)))
            .collect();

        let mut operations = Vec::new();
        for instruction in &instructions {
            let MirInstructionKind::Store { reference, value } = &instruction.kind else {
                continue;
            };
            let MirInstructionKind::Binary { op, left, .. } = &by_value[value].kind else {
                panic!("Store 的值应来自 Binary：{function:#?}");
            };
            let MirInstructionKind::Load {
                reference: load_reference,
            } = &by_value[left].kind
            else {
                panic!("Binary 左值应来自旧值 Load：{function:#?}");
            };
            assert_eq!(reference, load_reference, "读写必须使用同一 ReferenceId");
            operations.push(op.as_str());
        }
        assert_eq!(operations, vec!["加", "减", "乘", "除", "加", "加"]);

        let declaration_initial = |name: &str| {
            let declaration = analysis
                .declarations
                .iter()
                .find(|declaration| declaration.name == name)
                .unwrap();
            let declare = instructions
                .iter()
                .find(|instruction| {
                    matches!(
                        &instruction.kind,
                        MirInstructionKind::Declare { declaration: id, .. }
                            if id == &declaration.id
                    )
                })
                .unwrap();
            let MirInstructionKind::Declare { value, .. } = &declare.kind else {
                unreachable!()
            };
            *value
        };

        let old = declaration_initial("旧值");
        let MirInstructionKind::Load { .. } = &by_value[&old].kind else {
            panic!("后缀结果必须直接使用旧值 Load：{function:#?}");
        };
        let new = declaration_initial("新值");
        let MirInstructionKind::Binary { left, right, .. } = &by_value[&new].kind else {
            panic!("前缀结果必须使用新值 Binary：{function:#?}");
        };
        let MirInstructionKind::Load { .. } = &by_value[left].kind else {
            panic!("前缀 Update 应读取执行前的当前值：{function:#?}");
        };
        let MirInstructionKind::Constant(MirConstant::Int(1)) = &by_value[right].kind else {
            panic!("Update 右操作数应为 1：{function:#?}");
        };

        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 嵌套update保持外层旧值和内层写回顺序() {
        let source = "\
定义 函数 f(任意 x)
    x += x++
    返回 x
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = &function.blocks[0].instructions;
        assert_eq!(
            instructions.len(),
            8,
            "外层 Load/内层 Load/Const/Binary/Store/外层 Binary/Store/Return Load：{function:#?}"
        );

        let MirInstructionKind::Load {
            reference: outer_reference,
        } = &instructions[0].kind
        else {
            panic!("第一条应读取外层旧值：{function:#?}");
        };
        let outer_old = instructions[0].result.unwrap();
        let MirInstructionKind::Load {
            reference: inner_load_reference,
        } = &instructions[1].kind
        else {
            panic!("右值 Update 应在外部旧值 Load 后再次读取：{function:#?}");
        };
        let inner_load_reference = *inner_load_reference;
        let inner_old = instructions[1].result.unwrap();
        let one = instructions[2].result.unwrap();
        assert!(matches!(
            instructions[2].kind,
            MirInstructionKind::Constant(MirConstant::Int(1))
        ));
        let inner_new = instructions[3].result.unwrap();
        let MirInstructionKind::Binary {
            op: inner_op,
            left: inner_left,
            right: inner_right,
        } = &instructions[3].kind
        else {
            unreachable!()
        };
        assert_eq!(inner_op, "加");
        assert_eq!((*inner_left, *inner_right), (inner_old, one));
        let MirInstructionKind::Store {
            reference: inner_reference,
            value: stored,
        } = &instructions[4].kind
        else {
            unreachable!()
        };
        assert_eq!(inner_reference, &inner_load_reference);
        assert_eq!(*stored, inner_new);

        let outer_new = instructions[5].result.unwrap();
        let MirInstructionKind::Binary {
            op: outer_op,
            left: outer_left,
            right: outer_right,
        } = &instructions[5].kind
        else {
            unreachable!()
        };
        assert_eq!(outer_op, "加");
        assert_eq!((*outer_left, *outer_right), (outer_old, inner_old));
        let MirInstructionKind::Store {
            reference: final_reference,
            value: final_value,
        } = &instructions[6].kind
        else {
            unreachable!()
        };
        assert_eq!(final_reference, outer_reference);
        assert_eq!(*final_value, outer_new);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 下标读改写复用地址并保持右值和前后缀顺序() {
        let source = "\
定义 函数 f(任意 a, 任意 i)
    a[i] += i
    变量 旧值 = a[i]++
    变量 新值 = ++a[i]
    返回 旧值 加 新值
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = &function.blocks[0].instructions;
        let by_value: std::collections::HashMap<_, _> = instructions
            .iter()
            .filter_map(|instruction| instruction.result.map(|value| (value, instruction)))
            .collect();
        let positions: std::collections::HashMap<_, _> = instructions
            .iter()
            .enumerate()
            .filter_map(|(position, instruction)| instruction.result.map(|value| (value, position)))
            .collect();
        let sets: Vec<_> = instructions
            .iter()
            .filter(|instruction| matches!(instruction.kind, MirInstructionKind::IndexSet { .. }))
            .collect();
        assert_eq!(sets.len(), 3, "{function:#?}");

        let mut old_gets = Vec::new();
        for set in &sets {
            let MirInstructionKind::IndexSet {
                target: set_target,
                index: set_index,
                value,
            } = &set.kind
            else {
                unreachable!()
            };
            let MirInstructionKind::Binary { left, right, .. } = &by_value[value].kind else {
                panic!("IndexSet 应写入 Binary 新值：{function:#?}");
            };
            let MirInstructionKind::IndexGet { target, index } = &by_value[left].kind else {
                panic!("Binary 左值应来自旧 IndexGet：{function:#?}");
            };
            assert_eq!((target, index), (set_target, set_index));
            assert!(positions[target] < positions[left]);
            assert!(positions[index] < positions[left]);
            assert!(positions[left] < positions[right]);
            assert!(positions[right] < positions[value]);
            old_gets.push(*left);
        }

        let declaration_initial = |name: &str| {
            let declaration = analysis
                .declarations
                .iter()
                .find(|declaration| declaration.name == name)
                .unwrap();
            instructions
                .iter()
                .find_map(|instruction| match &instruction.kind {
                    MirInstructionKind::Declare {
                        declaration: id,
                        value,
                        ..
                    } if id == &declaration.id => Some(*value),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(declaration_initial("旧值"), old_gets[1]);
        let new = declaration_initial("新值");
        let MirInstructionKind::Binary { left, .. } = &by_value[&new].kind else {
            panic!("前缀结果应直接使用新值 Binary：{function:#?}");
        };
        assert_eq!(*left, old_gets[2]);
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 嵌套下标读改写只求值内层容器一次() {
        let source = "定义 函数 f(任意 m, 任意 i, 任意 j)\n返回 m[i][j]++\n结束\n";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = &function.blocks[0].instructions;
        let gets: Vec<_> = instructions
            .iter()
            .filter(|instruction| matches!(instruction.kind, MirInstructionKind::IndexGet { .. }))
            .collect();
        assert_eq!(gets.len(), 2, "{function:#?}");
        let inner = gets[0].result.unwrap();
        let outer_old = gets[1].result.unwrap();
        let MirInstructionKind::IndexGet {
            target: outer_target,
            index: outer_index,
        } = &gets[1].kind
        else {
            unreachable!()
        };
        assert_eq!(*outer_target, inner);

        let set = instructions
            .iter()
            .find(|instruction| matches!(instruction.kind, MirInstructionKind::IndexSet { .. }))
            .unwrap();
        let MirInstructionKind::IndexSet {
            target,
            index,
            value,
        } = &set.kind
        else {
            unreachable!()
        };
        assert_eq!((*target, *index), (*outer_target, *outer_index));
        let MirInstructionKind::Binary { left, .. } = &instructions
            .iter()
            .find(|instruction| instruction.result == Some(*value))
            .unwrap()
            .kind
        else {
            unreachable!()
        };
        assert_eq!(*left, outer_old);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 读改写拒绝非法目标运算符和非局部引用() {
        assert_rejected(
            "定义 函数 f(任意 x)\n对象.x += 1\n返回 x\n结束\n",
            "读改写只支持",
        );
        assert_rejected(
            "定义 变量 g = 1\n定义 函数 f()\ng += 1\n返回 g\n结束\n",
            "g 的读改写",
        );

        let source = "定义 函数 f(任意 x)\nx += 1\n返回 x\n结束\n";
        let (mut program, analysis) = fixture(source);
        let HirStmt::CompoundAssign { op, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        *op = "模".to_string();
        assert!(lower_first(&program, &analysis)
            .unwrap_err()
            .to_string()
            .contains("未知复合赋值运算符"));

        let source = "定义 函数 f(任意 x)\n变量 y = x++\n返回 y\n结束\n";
        let (mut program, analysis) = fixture(source);
        let HirStmt::Let { value, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        let HirExpr::Update { op, .. } = value else {
            unreachable!()
        };
        *op = "乘".to_string();
        assert!(lower_first(&program, &analysis)
            .unwrap_err()
            .to_string()
            .contains("未知自增自减运算符"));

        let mutate_reference = |source: &str, mutate: fn(&mut NameReference)| {
            let (program, mut analysis) = fixture(source);
            let reference = analysis
                .references
                .iter_mut()
                .find(|reference| {
                    matches!(
                        reference.resolution,
                        Resolution::Resolved {
                            access: Access::ReadWrite,
                            ..
                        }
                    )
                })
                .expect("应有 ReadWrite 引用");
            mutate(reference);
            lower_first(&program, &analysis).unwrap_err().to_string()
        };

        let error = mutate_reference(source, |reference| {
            let Resolution::Resolved { captured, .. } = &mut reference.resolution else {
                unreachable!()
            };
            *captured = true;
        });
        assert!(error.contains("普通局部绑定"), "{error}");

        let error = mutate_reference(source, |reference| {
            reference.resolution = Resolution::RuntimeFallback {
                access: Access::ReadWrite,
            };
        });
        assert!(error.contains("普通局部绑定"), "{error}");

        let (program, mut analysis) = fixture(source);
        analysis.references.retain(|reference| {
            !matches!(
                reference.resolution,
                Resolution::Resolved {
                    access: Access::ReadWrite,
                    ..
                }
            )
        });
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("找不到 x 的 ReadWrite"), "{error}");

        let (program, mut analysis) = fixture(source);
        let duplicate = analysis
            .references
            .iter()
            .find(|reference| {
                matches!(
                    reference.resolution,
                    Resolution::Resolved {
                        access: Access::ReadWrite,
                        ..
                    }
                )
            })
            .cloned()
            .unwrap();
        analysis.references.push(duplicate);
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("匹配多个 ReadWrite"), "{error}");
    }

    #[test]
    fn mixfix普通调用在名字解析前明确拒绝() {
        let (mut program, analysis) = fixture("定义 函数 f()\n返回 f()\n结束\n");
        let HirStmt::Return(values, _) = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        let HirExpr::Call { mixfix, .. } = &mut values[0] else {
            unreachable!()
        };
        *mixfix = Some(Box::new(fan_hir::HirMixfix {
            root: "f".to_string(),
            segments: vec!["f".to_string()],
            connectors: vec![String::new()],
            group_sizes: vec![0],
        }));
        assert!(lower_first(&program, &analysis)
            .unwrap_err()
            .to_string()
            .contains("mixfix"));
    }

    #[test]
    fn 各受支持位置的多值return保留全部表达式及顺序() {
        let cases = [
            ("定义 函数 f()\n返回 1, 2, 3\n结束\n", vec![3]),
            (
                "定义 函数 f(任意 x)\n如果 x 那么\n返回 1, 2\n否则\n返回 3, 4\n结束\n结束\n",
                vec![2, 2],
            ),
            (
                "定义 函数 f(任意 x)\n当 x 循环\n返回 1, 2, 3\n结束\n结束\n",
                vec![3],
            ),
            (
                "定义 函数 f(任意 x)\n遍历 x 中的 项\n返回 项, 1\n结束\n结束\n",
                vec![2],
            ),
        ];
        for (source, expected) in &cases {
            let (program, analysis) = fixture(source);
            let function = lower_first(&program, &analysis).unwrap();
            assert_eq!(lower_first(&program, &analysis).unwrap(), function);
            let actual: Vec<_> = function
                .blocks
                .iter()
                .filter_map(|block| match &block.terminator {
                    Some(MirTerminator::Return { values, .. }) if values.len() > 1 => {
                        Some(values.len())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(actual, *expected, "{function:#?}");
            validate_module(&module_with(function, analysis)).unwrap();
        }

        let (program, analysis) = fixture(cases[0].0);
        let function = lower_first(&program, &analysis).unwrap();
        let Some(MirTerminator::Return { values, .. }) = &return_blocks(&function)[0].terminator
        else {
            unreachable!()
        };
        let constants: Vec<_> = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter_map(
                |instruction| match (&instruction.result, &instruction.kind) {
                    (Some(value), MirInstructionKind::Constant(constant)) => {
                        Some((*value, constant))
                    }
                    _ => None,
                },
            )
            .collect();
        for (index, value) in values.iter().enumerate() {
            let (_, constant) = constants
                .iter()
                .find(|(candidate, _)| candidate == value)
                .unwrap();
            assert!(matches!(constant, MirConstant::Int(value) if *value == index as i64 + 1));
        }
    }

    #[test]
    fn tuple调用解构只求值一次并先检查再提取和声明() {
        let source = "\
定义 函数 pair()
    返回 1, 2
结束
定义 函数 f()
    变量 a、b = pair()
    a、b = pair()
    返回 a
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_straight_line_function(&program, &analysis, 1, FUNCTION).unwrap();
        let instructions = &function.blocks[0].instructions;
        let calls = instructions
            .iter()
            .filter(|instruction| matches!(instruction.kind, MirInstructionKind::Call { .. }))
            .count();
        assert_eq!(calls, 2, "每次解构只降低一次 RHS：{function:#?}");
        let checks: Vec<_> = instructions
            .iter()
            .filter(|instruction| {
                matches!(
                    instruction.kind,
                    MirInstructionKind::TupleCheckLen { expected: 2, .. }
                )
            })
            .collect();
        assert_eq!(checks.len(), 2);
        let gets: Vec<_> = instructions
            .iter()
            .filter_map(|instruction| match instruction.kind {
                MirInstructionKind::TupleGet { index, .. } => Some(index),
                _ => None,
            })
            .collect();
        assert_eq!(gets, vec![0, 1, 0, 1]);

        for check in checks {
            let check_position = instructions
                .iter()
                .position(|candidate| std::ptr::eq(candidate, check))
                .unwrap();
            let call_position = instructions
                .iter()
                .position(|instruction| matches!(instruction.kind, MirInstructionKind::Call { .. }))
                .unwrap();
            assert!(call_position < check_position);
        }
        let first_get = instructions
            .iter()
            .position(|instruction| matches!(instruction.kind, MirInstructionKind::TupleGet { .. }))
            .unwrap();
        let first_write = instructions
            .iter()
            .position(|instruction| {
                matches!(
                    instruction.kind,
                    MirInstructionKind::Declare { .. } | MirInstructionKind::Store { .. }
                )
            })
            .unwrap();
        assert!(first_get < first_write);
        validate_module(&module_with(function, analysis)).unwrap();
    }

    #[test]
    fn 显式列表和无初值多声明先求值再按真实身份声明() {
        for (source, expected_values) in [
            ("定义 函数 f()\n变量 a、b = 1, 2\n返回 a\n结束\n", 2),
            ("定义 函数 f()\n变量 a, b\n返回 a\n结束\n", 2),
        ] {
            let (program, analysis) = fixture(source);
            let function = lower_first(&program, &analysis).unwrap();
            let instructions = &function.blocks[0].instructions;
            let declares: Vec<_> = instructions
                .iter()
                .filter(|instruction| {
                    matches!(instruction.kind, MirInstructionKind::Declare { .. })
                })
                .collect();
            assert_eq!(declares.len(), 2, "{function:#?}");
            let first_declare = instructions
                .iter()
                .position(|instruction| {
                    matches!(instruction.kind, MirInstructionKind::Declare { .. })
                })
                .unwrap();
            let by_value: std::collections::HashMap<_, _> = instructions
                .iter()
                .filter_map(|instruction| instruction.result.map(|value| (value, instruction)))
                .collect();
            for declare in &declares {
                let MirInstructionKind::Declare {
                    declaration,
                    binding,
                    value,
                } = &declare.kind
                else {
                    unreachable!()
                };
                let record = analysis
                    .declarations
                    .iter()
                    .find(|candidate| candidate.id == *declaration)
                    .unwrap();
                assert!(matches!(record.kind, BindingKind::Local));
                assert_eq!(record.binding, Some(*binding));
                let producer = by_value[value];
                let producer_position = instructions
                    .iter()
                    .position(|candidate| std::ptr::eq(candidate, producer))
                    .unwrap();
                assert!(producer_position < first_declare);
                if expected_values == 0 {
                    assert!(matches!(
                        producer.kind,
                        MirInstructionKind::Constant(MirConstant::Nil)
                    ));
                }
            }
            assert_eq!(lower_first(&program, &analysis).unwrap(), function);
            validate_module(&module_with(function, analysis)).unwrap();
        }
    }

    #[test]
    fn 显式列表多赋值先降低全部右值再按write引用存储() {
        let source = "\
定义 函数 f()
    变量 a = 1
    变量 b = 2
    a、b = b, a
    返回 [a, b]
结束
";
        let (program, analysis) = fixture(source);
        let function = lower_first(&program, &analysis).unwrap();
        let instructions = &function.blocks[0].instructions;
        let first_store = instructions
            .iter()
            .position(|instruction| matches!(instruction.kind, MirInstructionKind::Store { .. }))
            .unwrap();
        let stores: Vec<_> = instructions
            .iter()
            .filter(|instruction| matches!(instruction.kind, MirInstructionKind::Store { .. }))
            .collect();
        assert_eq!(stores.len(), 2, "{function:#?}");
        let mut names = Vec::new();
        for store in stores {
            let MirInstructionKind::Store { reference, value } = &store.kind else {
                unreachable!()
            };
            let reference_record = analysis
                .references
                .iter()
                .find(|record| record.id == *reference)
                .unwrap();
            assert_eq!(reference_access(reference_record), Some(Access::Write));
            names.push(reference_record.name.as_str());
            let value_position = instructions
                .iter()
                .position(|instruction| instruction.result == Some(*value))
                .unwrap();
            assert!(value_position < first_store);
            assert!(matches!(
                instructions[value_position].kind,
                MirInstructionKind::Load { .. }
            ));
        }
        assert_eq!(names, vec!["a", "b"]);
        assert_eq!(lower_first(&program, &analysis).unwrap(), function);
        validate_module(&module_with(function, analysis)).unwrap();

        assert_rejected(
            "定义 函数 f()\n变量 a = 0\n变量 b = 0\na、b = 1, 2, 3\n返回 a\n结束\n",
            "数量不等",
        );
    }

    #[test]
    fn 多声明数量结构和身份异常明确拒绝() {
        assert_rejected(
            "定义 函数 f()\n变量 a、b = 1, 2, 3\n返回 a\n结束\n",
            "数量不等",
        );
        let source = "定义 函数 f()\n变量 a、b = 1, 2\n返回 a\n结束\n";
        let (mut program, mut analysis) = fixture(source);
        let HirStmt::MultiDecl { names, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        names[1] = "a".to_string();
        analysis
            .declarations
            .iter_mut()
            .find(|declaration| declaration.name == "b")
            .unwrap()
            .name = "a".to_string();
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("多个 Local 声明"), "{error}");

        let (mut program, analysis) = fixture(source);
        let HirStmt::MultiDecl { names, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        names[1] = "缺失".to_string();
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("找不到 缺失"), "{error}");

        let (program, mut analysis) = fixture(source);
        analysis
            .declarations
            .iter_mut()
            .find(|declaration| declaration.name == "b")
            .unwrap()
            .binding = None;
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("没有 BindingId"), "{error}");

        let (mut program, analysis) = fixture(source);
        let HirStmt::MultiDecl { names, .. } = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        names.clear();
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("至少需要一个名字"), "{error}");

        let (mut program, analysis) = fixture("定义 函数 f()\n返回 1\n结束\n");
        let HirStmt::Return(values, _) = &mut program.functions[0].body[0] else {
            unreachable!()
        };
        values[0] = HirExpr::Tuple {
            elements: vec![HirExpr::Int(1, Position::START)],
            pos: Position::START,
        };
        let error = lower_first(&program, &analysis).unwrap_err().to_string();
        assert!(error.contains("尚未支持表达式：Tuple"), "{error}");
    }

    #[test]
    fn 不支持的类型运算调用和控制流均显式失败() {
        let cases = [
            ("定义 函数 f(状态 x)\n返回 x\n结束\n", "参数类型尚未纳入"),
            (
                "定义 函数 f(任意 x)\n返回 打印(x)\n结束\n",
                "调用分类为 RuntimeFallback",
            ),
            (
                "定义 函数 f(任意 x)\n跳出\n结束\n",
                "跳出 只能出现在 While/Repeat",
            ),
            (
                "定义 函数 f(任意 x)\n如果 x 那么\n继续\n结束\n结束\n",
                "继续 只能出现在 While/Repeat",
            ),
            (
                "定义 函数 f(任意 x)\n遍历 x 中的 项\n返回 打印(项)\n结束\n结束\n",
                "调用分类为 RuntimeFallback",
            ),
        ];
        for (source, fragment) in cases {
            assert_rejected(source, fragment);
        }
    }

    #[test]
    fn 独立块仍明确拒绝() {
        let (mut program, analysis) = fixture("定义 函数 f(任意 x)\n变量 y = 1\n返回 x\n结束\n");
        let declaration = program.functions[0].body[0].clone();
        program.functions[0].body[0] = HirStmt::Block(vec![declaration]);
        let error = lower_first(&program, &analysis).unwrap_err();
        assert!(error.to_string().contains("Block"), "{error}");
    }

    #[test]
    fn 函数级元数据和参数边界显式失败() {
        let (mut program, analysis) = fixture("定义 函数 f(任意 x)\n返回 x\n结束\n");
        let original = program.functions[0].clone();

        program.functions[0].return_types = vec!["状态".to_string()];
        let error = lower_first(&program, &analysis).unwrap_err();
        assert!(error.to_string().contains("返回类型"), "{error}");

        program.functions[0] = original.clone();
        program.functions[0].params[0].default = Some(Box::new(HirExpr::Nil(Position::START)));
        assert!(lower_first(&program, &analysis)
            .unwrap_err()
            .to_string()
            .contains("默认参数"));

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
    }

    #[test]
    fn 函数标签完整保留且不生成体指令() {
        let (mut program, analysis) = fixture(
            "@测试(1, 说明 = \"示例\")\n@另一个(未知名字)\n定义 函数 f(任意 x)\n返回 x\n结束\n",
        );
        let tagged = lower_first(&program, &analysis).unwrap();
        assert_eq!(tagged.tags, program.functions[0].tags);
        assert_eq!(tagged.tags.len(), 2);
        assert_eq!(tagged.tags[0].type_name, "测试");
        assert_eq!(tagged.tags[0].positional.len(), 1);
        assert_eq!(tagged.tags[0].named.len(), 1);
        assert_eq!(tagged.tags[1].type_name, "另一个");
        assert_eq!(lower_first(&program, &analysis).unwrap(), tagged);

        program.functions[0].tags.clear();
        let untagged = lower_first(&program, &analysis).unwrap();
        assert_eq!(tagged.blocks, untagged.blocks);
        validate_module(&module_with(tagged, analysis)).unwrap();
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
