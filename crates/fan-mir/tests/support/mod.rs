//! 仅用于集成测试的单函数 MIR 执行与 tree/VM 参考辅助。
//!
//! 这里不是生产 VM：只支持参数和当前调用帧内的局部 BindingId，不支持调用、
//! 捕获、模块全局或运行时链接。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use fan_code::{compile_program_for_vm, VmCodegen};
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

pub fn assert_i64_parity(source: &str, args: &[i64]) -> i64 {
    let values: Vec<Object> = args.iter().copied().map(Object::Int).collect();
    let result = assert_object_parity(source, &values);
    let Object::Int(value) = result else {
        panic!("四方对拍应返回 Int，实际 {result:?}");
    };
    value
}

/// 对同一源码和参数比较 MIR、tree、AST VM 与 HIR VM 的成功返回值。
/// 参数以源码字面量形式传给参考程序，因此当前只用于测试支持的标量。
pub fn assert_object_parity(source: &str, args: &[Object]) -> Object {
    let module = lower_source(source);
    let mir = execute(&module, args.to_vec())
        .unwrap_or_else(|error| panic!("MIR 执行失败：{error}\n源码：{source}"));
    let arg_source = args
        .iter()
        .map(object_source_literal)
        .collect::<Vec<_>>()
        .join(", ");
    let reference_source = format!("{source}\nf({arg_source})\n");

    let tree = tree_return(&reference_source);
    let ast_vm = vm_return(&reference_source, VmCodegen::Ast);
    let hir_vm = vm_return(&reference_source, VmCodegen::Hir);

    for (engine, other) in [("tree", &tree), ("AST VM", &ast_vm), ("HIR VM", &hir_vm)] {
        assert_eq!(
            &mir, other,
            "MIR 与 {engine} 返回值不一致\n源码：{source}\n参数：{args:?}"
        );
    }
    mir
}

fn tree_return(reference_source: &str) -> Object {
    let (program, errors) = fan_parser::parse_program(reference_source);
    assert!(
        errors.is_empty(),
        "tree 参考源码解析失败：{errors:?}\n源码：{reference_source}"
    );
    fan_eval::run_program(&program)
        .unwrap_or_else(|error| panic!("tree 参考执行失败：{error}\n源码：{reference_source}"))
}

fn vm_return(reference_source: &str, codegen: VmCodegen) -> Object {
    let (program, errors) = fan_parser::parse_program(reference_source);
    assert!(
        errors.is_empty(),
        "{codegen:?} VM 参考源码解析失败：{errors:?}\n源码：{reference_source}"
    );
    let chunk = compile_program_for_vm(&program, codegen).unwrap_or_else(|error| {
        panic!("{codegen:?} VM 编译失败：{error}\n源码：{reference_source}")
    });
    let runtime = Rc::new(RefCell::new(fan_object::Runtime::new()));
    fan_eval::register_builtins(&mut runtime.borrow_mut());
    let mut vm = fan_vm::Vm::new(&chunk, runtime);
    vm.run().unwrap_or_else(|error| {
        panic!("{codegen:?} VM 执行失败：{error}\n源码：{reference_source}")
    })
}

fn object_source_literal(value: &Object) -> String {
    match value {
        Object::Int(value) => value.to_string(),
        Object::Float(value) => value.to_string(),
        Object::Bool(true) => "真".to_string(),
        Object::Bool(false) => "假".to_string(),
        Object::Nil => "空".to_string(),
        other => panic!("参考调用暂不支持将 {other:?} 转为源码字面量"),
    }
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
