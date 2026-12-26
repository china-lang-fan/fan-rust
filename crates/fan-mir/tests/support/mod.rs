//! 仅用于集成测试的单函数 MIR 执行与 tree 参考辅助。
//!
//! 这里不是生产 VM：只支持参数和当前调用帧内的局部 BindingId，不支持调用、
//! 捕获、模块全局或运行时链接。

use std::collections::HashMap;

use fan_eval::operators;
use fan_hir::{analyze_bindings, Resolution};
use fan_mir::{
    lower_straight_line_function, validate_module, AnalysisModuleId, BindingId, MirBlockId,
    MirConstant, MirFunctionId, MirInstruction, MirInstructionKind, MirModule, MirTerminator,
    MirValueId,
};
pub use fan_object::Object;

pub const MODULE: AnalysisModuleId = AnalysisModuleId(71);
const MAX_STEPS: usize = 100_000;

pub fn lower_source(source: &str) -> MirModule {
    let (program, errors) = fan_parser::parse_program(source);
    assert!(errors.is_empty(), "解析失败：{errors:?}\n源码：{source}");
    let hir = fan_hir::lower_program(&program).expect("HIR 应降级成功");
    let analysis = analyze_bindings(&hir, MODULE).expect("绑定分析应成功");
    let id = MirFunctionId {
        module: MODULE,
        index: 0,
    };
    let function =
        lower_straight_line_function(&hir, &analysis, 0, id).expect("测试函数应能降级到 MIR");
    let module = MirModule {
        module: MODULE,
        bindings: analysis,
        functions: vec![function],
    };
    validate_module(&module).expect("生成的 MIR 应通过结构验证");
    module
}

pub fn execute(module: &MirModule, args: Vec<Object>) -> Result<Object, String> {
    validate_module(module).map_err(|error| format!("模块结构无效：{error}"))?;
    let function = module
        .functions
        .first()
        .ok_or_else(|| "测试模块没有函数".to_string())?;
    if args.len() != function.params.len() {
        return Err(format!(
            "参数数量不符：需要 {}，实际 {}",
            function.params.len(),
            args.len()
        ));
    }

    let blocks: HashMap<MirBlockId, usize> = function
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| (block.id, index))
        .collect();
    let mut bindings = HashMap::new();
    let mut values = HashMap::new();
    for (param, value) in function.params.iter().zip(args) {
        bindings.insert(param.binding, value.clone());
        values.insert(param.value, value);
    }

    let mut current = function.blocks[0].id;
    let mut previous = None;
    let mut steps = 0usize;

    loop {
        let block_index = *blocks
            .get(&current)
            .ok_or_else(|| format!("未知基本块 {current:?}"))?;
        let block = &function.blocks[block_index];

        for instruction in &block.instructions {
            tick(&mut steps, current)?;
            execute_instruction(module, instruction, previous, &mut bindings, &mut values)?;
        }

        tick(&mut steps, current)?;
        match block.terminator.as_ref() {
            Some(MirTerminator::Jump { target, .. }) => {
                previous = Some(current);
                current = *target;
            }
            Some(MirTerminator::Branch {
                condition,
                then_block,
                else_block,
                ..
            }) => {
                let condition = read_value(&values, *condition)?;
                let condition = condition.unwrap_named();
                let Object::Bool(condition) = condition else {
                    return Err(format!(
                        "Branch 条件必须是 Bool，实际为 {}",
                        condition.kind()
                    ));
                };
                previous = Some(current);
                current = if condition { *then_block } else { *else_block };
            }
            Some(MirTerminator::Return {
                values: returned, ..
            }) => {
                if returned.len() != 1 {
                    return Err(format!(
                        "测试执行器只支持单值 Return，实际 {} 个",
                        returned.len()
                    ));
                }
                return read_value(&values, returned[0]);
            }
            None => return Err(format!("块 {current:?} 缺少终止符")),
        }
    }
}

pub fn execute_i64(source: &str, args: &[i64]) -> Result<i64, String> {
    let module = lower_source(source);
    let args = args.iter().copied().map(Object::Int).collect();
    match execute(&module, args)? {
        Object::Int(value) => Ok(value),
        other => Err(format!("预期 Int 返回值，实际 {}", other.kind())),
    }
}

pub fn tree_return(source: &str, args: &[i64]) -> Object {
    let args: Vec<String> = args.iter().map(|value| value.to_string()).collect();
    tree_return_with_args(source, &args)
}

pub fn tree_return_with_args(source: &str, args: &[String]) -> Object {
    let args = args.join(", ");
    let source = format!("{source}\nf({args})\n");
    let (program, errors) = fan_parser::parse_program(&source);
    assert!(errors.is_empty(), "参考源码解析失败：{errors:?}");
    fan_eval::run_program(&program).expect("tree 参考执行应成功")
}

pub fn assert_i64_parity(source: &str, args: &[i64]) -> i64 {
    let mir = execute_i64(source, args).expect("MIR 执行应成功");
    let tree = tree_return(source, args);
    let Object::Int(tree) = tree else {
        panic!("tree 应返回 Int，实际 {tree:?}");
    };
    assert_eq!(mir, tree, "MIR 与 tree 返回值不一致\n源码：{source}");
    mir
}

fn tick(steps: &mut usize, block: MirBlockId) -> Result<(), String> {
    *steps += 1;
    if *steps > MAX_STEPS {
        return Err(format!("执行超过 {MAX_STEPS} 步，当前块 {block:?}"));
    }
    Ok(())
}

fn execute_instruction(
    module: &MirModule,
    instruction: &MirInstruction,
    previous: Option<MirBlockId>,
    bindings: &mut HashMap<BindingId, Object>,
    values: &mut HashMap<MirValueId, Object>,
) -> Result<(), String> {
    let pos = instruction.pos;
    match &instruction.kind {
        MirInstructionKind::Constant(constant) => {
            let result = instruction.result.expect("结构验证已保证 Constant 有结果");
            let value = match constant {
                MirConstant::Int(value) => Object::Int(*value),
                MirConstant::Float(value) => Object::Float(*value),
                MirConstant::Bool(value) => Object::Bool(*value),
                MirConstant::Str(value) => Object::Str(value.clone().into()),
                MirConstant::Char(value) => Object::Char(*value),
                MirConstant::Nil => Object::Nil,
            };
            values.insert(result, value);
        }
        MirInstructionKind::Unary { op, operand } => {
            let result = instruction.result.unwrap();
            let operand = read_value(values, *operand)?;
            let value = operators::unary(pos, op, &operand).map_err(|e| e.to_string())?;
            values.insert(result, value);
        }
        MirInstructionKind::Binary { op, left, right } => {
            if matches!(op.as_str(), "且" | "或" | "&&" | "||") {
                return Err(format!("未规范化的短路 Binary {op} 不应直接执行：{pos:?}"));
            }
            let result = instruction.result.unwrap();
            let left = read_value(values, *left)?;
            let right = read_value(values, *right)?;
            let value = apply_binary(op, pos, &left, &right)?;
            values.insert(result, value);
        }
        MirInstructionKind::Load { reference } => {
            let result = instruction.result.unwrap();
            let binding = resolved_binding(module, *reference, false)?;
            let value = bindings
                .get(&binding)
                .cloned()
                .ok_or_else(|| format!("BindingId {binding:?} 尚未初始化"))?;
            values.insert(result, value);
        }
        MirInstructionKind::Store { reference, value } => {
            let binding = resolved_binding(module, *reference, true)?;
            let value = read_value(values, *value)?;
            bindings.insert(binding, value);
        }
        MirInstructionKind::Declare { binding, value, .. } => {
            let value = read_value(values, *value)?;
            bindings.insert(*binding, value);
        }
        MirInstructionKind::Phi { inputs } => {
            let result = instruction.result.unwrap();
            let previous = previous
                .ok_or_else(|| format!("入口块 Phi {result:?} 没有直接前驱，无法选择输入"))?;
            let mut matched = inputs.iter().filter(|input| input.block == previous);
            let input = matched
                .next()
                .ok_or_else(|| format!("Phi {result:?} 缺少来自前驱块 {previous:?} 的输入"))?;
            if matched.next().is_some() {
                return Err(format!("Phi {result:?} 来自 {previous:?} 的输入重复"));
            }
            let value = read_value(values, input.value)?;
            values.insert(result, value);
        }
        MirInstructionKind::Call { .. } | MirInstructionKind::IndirectCall { .. } => {
            return Err("测试 MIR 执行器不支持 Call/IndirectCall".to_string());
        }
    }
    Ok(())
}

fn resolved_binding(
    module: &MirModule,
    reference: fan_mir::ReferenceId,
    write: bool,
) -> Result<BindingId, String> {
    let record = module
        .bindings
        .references
        .get(reference.index as usize)
        .filter(|record| record.id == reference && reference.module == module.module)
        .ok_or_else(|| format!("ReferenceId {reference:?} 不在当前分析表中"))?;
    match &record.resolution {
        Resolution::Resolved {
            binding, captured, ..
        } if !captured => Ok(*binding),
        Resolution::Resolved { captured: true, .. } => Err(format!(
            "测试执行器不支持捕获引用 {} ({reference:?})",
            record.name
        )),
        Resolution::RuntimeFallback { .. } => Err(format!(
            "测试执行器不支持未链接的运行时全局名字 {} ({reference:?})",
            record.name
        )),
        other => Err(format!(
            "测试执行器不支持{}引用 {} ({reference:?})：{other:?}",
            if write { "写入" } else { "读取" },
            record.name
        )),
    }
}

fn read_value(values: &HashMap<MirValueId, Object>, id: MirValueId) -> Result<Object, String> {
    values
        .get(&id)
        .cloned()
        .ok_or_else(|| format!("ValueId {id:?} 尚未定义或不可用"))
}

fn apply_binary(
    op: &str,
    pos: fan_ast::Position,
    left: &Object,
    right: &Object,
) -> Result<Object, String> {
    let result = match op {
        "加" | "+" => operators::add(pos, left, right),
        "减" | "-" => operators::sub(pos, left, right),
        "乘" | "*" => operators::mul(pos, left, right),
        "除" | "/" => operators::div(pos, left, right),
        "取余" | "%" => operators::modulus(pos, left, right),
        "等于" | "==" => operators::eq(pos, left, right),
        "不等于" | "!=" => {
            match operators::eq(pos, left, right).map_err(|error| error.to_string())? {
                Object::Bool(value) => Ok(Object::Bool(!value)),
                other => Ok(other),
            }
        }
        "小于" | "<" => operators::compare(pos, left, right, &[-1]),
        "小于等于" | "<=" => operators::compare(pos, left, right, &[0, -1]),
        "大于" | ">" => operators::compare(pos, left, right, &[1]),
        "大于等于" | ">=" => operators::compare(pos, left, right, &[0, 1]),
        "位与" | "&" => operators::bitwise(pos, left, right, "位与"),
        "位或" | "|" => operators::bitwise(pos, left, right, "位或"),
        "异或" | "^" => operators::bitwise(pos, left, right, "异或"),
        "左移" | "<<" => operators::bitwise(pos, left, right, "左移"),
        "右移" | ">>" => operators::bitwise(pos, left, right, "右移"),
        other => return Err(format!("未知或不受支持的二元运算符：{other}")),
    };
    result.map_err(|error| error.to_string())
}
