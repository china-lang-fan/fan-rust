//! 仅用于集成测试的 MIR 执行与 tree/VM 参考辅助。
//!
//! 这里不是生产 VM：支持同模块直接调用、独立递归帧和显式 NativeAlias 的测试 Runtime 调用，
//! 不支持捕获、模块全局、动态函数值、跨模块调用或通用模块链接。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use fan_code::{compile_program_for_vm, VmCodegen};
use fan_eval::operators;
use fan_hir::{analyze_bindings, DeclarationId, Resolution};
use fan_mir::{
    lower_straight_line_function, validate_module, AnalysisModuleId, BindingId, MirBlockId,
    MirConstant, MirFunction, MirFunctionId, MirInstruction, MirInstructionKind, MirIterRole,
    MirModule, MirTerminator, MirValueId,
};
pub use fan_object::Object;

pub const MODULE: AnalysisModuleId = AnalysisModuleId(71);
const MAX_STEPS: usize = 100_000;
const MAX_CALL_DEPTH: usize = 1_000;

fn try_lower_source(source: &str) -> Result<MirModule, String> {
    let (program, errors) = fan_parser::parse_program(source);
    assert!(errors.is_empty(), "解析失败：{errors:?}\n源码：{source}");
    let hir = fan_hir::lower_program(&program).expect("HIR 应降级成功");
    let analysis = analyze_bindings(&hir, MODULE).expect("绑定分析应成功");
    let mut functions = Vec::with_capacity(hir.functions.len());
    for (hir_index, hir_function) in hir.functions.iter().enumerate() {
        if hir_function.native.is_some() {
            continue;
        }
        let id = MirFunctionId {
            module: MODULE,
            index: functions.len() as u32,
        };
        let function = lower_straight_line_function(&hir, &analysis, hir_index, id)
            .map_err(|error| format!("测试函数 functions[{hir_index}] 降级失败：{error}"))?;
        functions.push(function);
    }
    let module = MirModule {
        module: MODULE,
        bindings: analysis,
        functions,
    };
    validate_module(&module).map_err(|error| format!("生成的 MIR 结构无效：{error}"))?;
    Ok(module)
}

pub fn lower_source(source: &str) -> MirModule {
    try_lower_source(source).unwrap_or_else(|error| panic!("{error}\n源码：{source}"))
}

pub fn lower_source_should_fail(source: &str, fragment: &str) -> bool {
    let error = try_lower_source(source).expect_err("预期 MIR 降级失败");
    assert!(error.contains(fragment), "错误应包含 {fragment:?}：{error}");
    true
}

struct Frame {
    function_index: usize,
    block_index: usize,
    instruction_index: usize,
    previous: Option<MirBlockId>,
    bindings: HashMap<BindingId, Object>,
    values: HashMap<MirValueId, Object>,
    pending_result: Option<MirValueId>,
}

pub fn execute(module: &MirModule, args: Vec<Object>) -> Result<Object, String> {
    execute_named(module, None, args)
}

pub fn test_error(message: &str) -> Object {
    Object::Error(Rc::new(RefCell::new(fan_object::ErrorValue::new(message))))
}

pub fn execute_named(
    module: &MirModule,
    function_name: Option<&str>,
    args: Vec<Object>,
) -> Result<Object, String> {
    let runtime = Rc::new(RefCell::new(fan_object::Runtime::new()));
    fan_eval::register_builtins(&mut runtime.borrow_mut());
    execute_named_with_runtime(module, function_name, args, runtime)
}

pub fn execute_named_with_runtime(
    module: &MirModule,
    function_name: Option<&str>,
    args: Vec<Object>,
    runtime: Rc<RefCell<fan_object::Runtime>>,
) -> Result<Object, String> {
    validate_module(module).map_err(|error| format!("模块结构无效：{error}"))?;
    let function_index = match function_name {
        Some(name) => {
            let mut matches = module
                .functions
                .iter()
                .enumerate()
                .filter(|(_, function)| function.name == name);
            let (index, _) = matches
                .next()
                .ok_or_else(|| format!("找不到名为 {name} 的测试函数"))?;
            if matches.next().is_some() {
                return Err(format!("名为 {name} 的测试函数不唯一，拒绝猜测入口"));
            }
            index
        }
        None => 0,
    };
    let function = module
        .functions
        .get(function_index)
        .ok_or_else(|| "测试模块没有函数".to_string())?;
    check_arity(function, &args)?;
    check_argument_types(function, &args)
        .map_err(|error| format!("函数 {} 参数无效：{error}", function.name))?;
    check_return_signature(function)?;
    let mut frames = vec![make_frame(function_index, function, args)];
    let mut steps = 0usize;

    loop {
        let frame_index = frames.len() - 1;
        if frames[frame_index].block_index
            >= module.functions[frames[frame_index].function_index]
                .blocks
                .len()
        {
            return Err("当前基本块索引无效".to_string());
        }
        let function = &module.functions[frames[frame_index].function_index];
        let block_index = frames[frame_index].block_index;
        let block = &function.blocks[block_index];

        if frames[frame_index].instruction_index < block.instructions.len() {
            let instruction_index = frames[frame_index].instruction_index;
            let instruction = &block.instructions[instruction_index];
            let current = block.id;
            tick(&mut steps, current)?;
            frames[frame_index].instruction_index += 1;

            if let MirInstructionKind::Call {
                reference,
                target,
                args,
            } = &instruction.kind
            {
                let result = instruction
                    .result
                    .ok_or_else(|| format!("Call 缺少结果 ValueId：{:?}", instruction.pos))?;
                if target.is_none() && args.iter().any(|arg| arg.spread) {
                    return Err("测试执行器不支持 native/未链接 Call 的展开实参".to_string());
                }
                let mut call_args = Vec::new();
                for arg in args {
                    let value = read_value(&frames[frame_index].values, arg.value)?;
                    if !arg.spread {
                        call_args.push(value);
                        continue;
                    }
                    match value.unwrap_named() {
                        Object::Array(array) => call_args.extend(array.elements()),
                        other => {
                            return Err(format!(
                                "展开实参 ... 仅支持数组，实际为 {}",
                                other.kind()
                            ));
                        }
                    }
                }
                let Some(target) = target else {
                    let spec = native_spec_for_reference(module, *reference).ok_or_else(|| {
                        format!(
                            "测试执行器不支持未链接/动态 Call（位置 {:?}）",
                            instruction.pos
                        )
                    })?;
                    let native = runtime.borrow().lookup_native(spec).ok_or_else(|| {
                        format!(
                            "未注册 native 契约 {spec:?}（调用位置 {:?}）",
                            instruction.pos
                        )
                    })?;
                    native.check_arity(call_args.len()).map_err(|error| {
                        format!(
                            "native {spec:?} 参数无效（位置 {:?}）：{error}",
                            instruction.pos
                        )
                    })?;
                    let native_result = {
                        let mut runtime = runtime.borrow_mut();
                        (native.func)(&mut runtime, call_args).map_err(|error| {
                            format!(
                                "native {spec:?} 执行失败（位置 {:?}）：{error}",
                                instruction.pos
                            )
                        })?
                    };
                    let value = match native_result.as_slice() {
                        [] => Object::Nil,
                        [value] => value.clone(),
                        values => {
                            return Err(format!(
                                "native {spec:?} 返回 {} 个值；多值 native 返回尚未支持（位置 {:?}）",
                                values.len(),
                                instruction.pos
                            ));
                        }
                    };
                    frames[frame_index].values.insert(result, value);
                    continue;
                };
                let callee_index = function_index_for_declaration(module, *target)?;
                let callee = &module.functions[callee_index];
                check_arity(callee, &call_args)
                    .map_err(|error| format!("调用 {} 时参数无效：{error}", callee.name))?;
                check_argument_types(callee, &call_args)
                    .map_err(|error| format!("调用 {} 时参数类型无效：{error}", callee.name))?;
                check_return_signature(callee)
                    .map_err(|error| format!("调用 {} 时返回契约无效：{error}", callee.name))?;
                if frames.len() >= MAX_CALL_DEPTH {
                    return Err(format!(
                        "调用深度超过 {MAX_CALL_DEPTH} 层，当前函数 {}，调用位置 {:?}",
                        callee.name, instruction.pos
                    ));
                }
                frames[frame_index].pending_result = Some(result);
                frames.push(make_frame(callee_index, callee, call_args));
                continue;
            }

            let frame = &mut frames[frame_index];
            execute_instruction(
                module,
                instruction,
                frame.previous,
                &mut frame.bindings,
                &mut frame.values,
            )?;
            continue;
        }

        tick(&mut steps, block.id)?;
        let frame = &mut frames[frame_index];
        match block.terminator.as_ref() {
            Some(MirTerminator::Jump { target, .. }) => {
                frame.previous = Some(block.id);
                frame.block_index = block_index_for(function, *target)?;
                frame.instruction_index = 0;
            }
            Some(MirTerminator::Branch {
                condition,
                then_block,
                else_block,
                ..
            }) => {
                let condition = read_value(&frame.values, *condition)?;
                let condition = condition.unwrap_named();
                let Object::Bool(condition) = condition else {
                    return Err(format!(
                        "Branch 条件必须是 Bool，实际为 {}",
                        condition.kind()
                    ));
                };
                frame.previous = Some(block.id);
                let target = if condition { *then_block } else { *else_block };
                frame.block_index = block_index_for(function, target)?;
                frame.instruction_index = 0;
            }
            Some(MirTerminator::Return {
                values: returned,
                pos: return_pos,
            }) => {
                if returned.is_empty() {
                    return Err("测试执行器不支持手工构造的空 values Return".to_string());
                }
                let values = returned
                    .iter()
                    .map(|value| read_value(&frame.values, *value))
                    .collect::<Result<Vec<_>, _>>()?;
                check_return_values(function, &values, *return_pos)?;
                let value = match values.as_slice() {
                    [value] => value.clone(),
                    values => Object::tuple(values.to_vec()),
                };
                if frames.len() == 1 {
                    return Ok(value);
                }
                frames.pop();
                let caller = frames.last_mut().expect("调用方帧应存在");
                let result = caller
                    .pending_result
                    .take()
                    .ok_or_else(|| "调用方缺少 Call 结果位置".to_string())?;
                caller.values.insert(result, value);
            }
            None => return Err(format!("块 {:?} 缺少终止符", block.id)),
        }
    }
}

fn make_frame(function_index: usize, function: &MirFunction, args: Vec<Object>) -> Frame {
    let mut bindings = HashMap::new();
    let mut values = HashMap::new();
    let variadic = function.params.last().is_some_and(|param| param.variadic);
    let fixed = function.params.len() - usize::from(variadic);
    for (param, value) in function.params.iter().take(fixed).zip(args.iter().cloned()) {
        bindings.insert(param.binding, value.clone());
        values.insert(param.value, value);
    }
    if variadic {
        let rest = args[fixed..].to_vec();
        let value = Object::array(rest);
        let param = function.params.last().expect("variadic 参数应存在");
        bindings.insert(param.binding, value.clone());
        values.insert(param.value, value);
    }
    Frame {
        function_index,
        block_index: 0,
        instruction_index: 0,
        previous: None,
        bindings,
        values,
        pending_result: None,
    }
}

fn check_arity(function: &MirFunction, args: &[Object]) -> Result<(), String> {
    let variadic = function.params.last().is_some_and(|param| param.variadic);
    let fixed = function.params.len() - usize::from(variadic);
    let valid = if variadic {
        args.len() >= fixed
    } else {
        args.len() == function.params.len()
    };
    if !valid {
        let expected = if variadic {
            format!("至少 {fixed}")
        } else {
            function.params.len().to_string()
        };
        return Err(format!(
            "参数数量不符：函数 {} 需要 {}，实际 {}",
            function.name,
            expected,
            args.len()
        ));
    }
    Ok(())
}

fn check_argument_types(function: &MirFunction, args: &[Object]) -> Result<(), String> {
    let variadic = function.params.last().is_some_and(|param| param.variadic);
    let fixed = function.params.len() - usize::from(variadic);
    for (param, value) in function.params.iter().take(fixed).zip(args) {
        check_value_type(param, value)?;
    }
    if variadic {
        let param = function.params.last().expect("variadic 参数应存在");
        check_supported_param_type(param)
            .map_err(|error| format!("variadic rest 类型契约无效：{error}"))?;
        for (index, value) in args[fixed..].iter().enumerate() {
            check_value_type(param, value)
                .map_err(|error| format!("rest 元素 {index} 无效：{error}"))?;
        }
    }
    Ok(())
}

fn is_supported_primitive_type(type_name: &str) -> bool {
    matches!(
        type_name,
        "" | "整数" | "小数" | "字符串" | "布尔" | "数组" | "字典" | "字符" | "字节"
    )
}

fn is_supported_signature_type(type_name: &str) -> bool {
    matches!(type_name, "空" | "错误") || is_supported_primitive_type(type_name)
}

fn check_supported_param_type(param: &fan_mir::MirParam) -> Result<(), String> {
    if is_supported_signature_type(&param.type_name) {
        Ok(())
    } else {
        Err(format!(
            "参数 {} 的类型 {} 不在受限基本类型检查子集",
            param.name, param.type_name
        ))
    }
}

fn check_value_type(param: &fan_mir::MirParam, value: &Object) -> Result<(), String> {
    check_supported_param_type(param)?;
    check_declared_value(&param.type_name, value, || format!("参数 {}", param.name))
}

fn check_declared_value(
    type_name: &str,
    value: &Object,
    context: impl Fn() -> String,
) -> Result<(), String> {
    if type_name.is_empty() {
        return Ok(());
    }
    if let Object::Named(_) = value {
        return Err(format!(
            "{} 的 Named 包装不在受限基本类型检查子集",
            context()
        ));
    }
    if type_name == "字节" {
        if let Object::Int(value) = value {
            if !(0..=255).contains(value) {
                return Err(format!("{} 字节超出范围：{value}（允许 0–255）", context()));
            }
        }
    }
    let matches = match type_name {
        "整数" => matches!(value, Object::Int(_)),
        "小数" => matches!(value, Object::Float(_)),
        "字符串" => matches!(value, Object::Str(_)),
        "布尔" => matches!(value, Object::Bool(_)),
        "数组" => matches!(value, Object::Array(_)),
        "字典" => matches!(value, Object::Dict(_)),
        "字符" => matches!(value, Object::Char(_)),
        "空" => matches!(value, Object::Nil),
        "错误" => matches!(value, Object::Nil | Object::Error(_)),
        "字节" => match value {
            Object::Byte(_) => true,
            Object::Int(value) => (0..=255).contains(value),
            _ => false,
        },
        "" => true,
        _ => unreachable!("调用方应先验证声明类型"),
    };
    if !matches {
        let actual = match value {
            Object::Int(value) => format!("整数 {value}"),
            Object::Float(value) => format!("小数 {value}"),
            Object::Str(_) => "字符串".to_string(),
            Object::Bool(_) => "布尔".to_string(),
            Object::Byte(value) => format!("字节 {value}"),
            Object::Char(value) => format!("字符 {value}"),
            Object::Array(_) => "数组".to_string(),
            Object::Dict(_) => "字典".to_string(),
            other => format!("{}（{other:?}）", other.kind()),
        };
        return Err(format!(
            "{} 类型不匹配：声明为 {type_name}，实际为 {actual}",
            context()
        ));
    }
    Ok(())
}

fn check_return_signature(function: &MirFunction) -> Result<(), String> {
    for (index, type_name) in function.return_types.iter().enumerate() {
        if type_name.is_empty() || !is_supported_signature_type(type_name) {
            return Err(format!(
                "函数 {} 的第 {} 个返回类型 {type_name} 不在受限基本类型检查子集",
                function.name,
                index + 1
            ));
        }
    }
    Ok(())
}

fn check_return_values(
    function: &MirFunction,
    values: &[Object],
    pos: fan_ast::Position,
) -> Result<(), String> {
    if function.return_types.is_empty() {
        return Ok(());
    }
    if values.len() != function.return_types.len() {
        return Err(format!(
            "函数 {} 返回值数量不符：声明 {} 个，实际 {} 个（Return 位置 {pos:?}）",
            function.name,
            function.return_types.len(),
            values.len()
        ));
    }
    for (index, (type_name, value)) in function.return_types.iter().zip(values).enumerate() {
        check_declared_value(type_name, value, || format!("第 {} 个返回值", index + 1))
            .map_err(|error| format!("函数 {} 返回无效（位置 {pos:?}）：{error}", function.name))?;
    }
    Ok(())
}

fn native_spec_for_reference(module: &MirModule, reference: fan_mir::ReferenceId) -> Option<&str> {
    module
        .bindings
        .references
        .get(reference.index as usize)
        .filter(|record| record.id == reference)
        .and_then(|record| match &record.resolution {
            Resolution::NativeAlias { spec, .. } => Some(spec.as_str()),
            _ => None,
        })
}

fn function_index_for_declaration(
    module: &MirModule,
    declaration: DeclarationId,
) -> Result<usize, String> {
    module
        .functions
        .iter()
        .position(|function| function.declaration == declaration)
        .ok_or_else(|| format!("找不到 DeclarationId {declaration:?} 对应的已降级函数"))
}

fn block_index_for(function: &MirFunction, block: MirBlockId) -> Result<usize, String> {
    function
        .blocks
        .iter()
        .position(|candidate| candidate.id == block)
        .ok_or_else(|| format!("未知基本块 {block:?}"))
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
/// 参数以源码字面量或受限测试转换形式传给参考程序；不支持的对象会明确 panic。
pub fn assert_object_parity(source: &str, args: &[Object]) -> Object {
    let module = lower_source(source);
    let mir = execute(&module, args.to_vec())
        .unwrap_or_else(|error| panic!("MIR 执行失败：{error}\n源码：{source}"));
    let arg_source = args
        .iter()
        .map(object_source_literal)
        .collect::<Vec<_>>()
        .join(", ");
    let byte_helper = if args.iter().any(|arg| matches!(arg, Object::Byte(_))) {
        "\n定义 函数 __mir测试字节参数(任意 n)\n变量 值、成功 = n 转为 字节\n返回 值\n结束\n"
    } else {
        ""
    };
    let reference_source = format!("{source}\n{byte_helper}\nf({arg_source})\n");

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

fn ensure_aligned_primitive_cast(
    value: &Object,
    target: fan_mir::MirPrimitiveType,
) -> Result<(), String> {
    let source = fan_object::runtime_type_name(value);
    let tree_conversion = || fan_eval::convert_to_primitive_kind(value, target.runtime_kind());
    let divergent = match target {
        fan_mir::MirPrimitiveType::Boolean => {
            matches!(value, Object::Float(_))
                || matches!(value, Object::Str(_)) && tree_conversion().is_some()
        }
        fan_mir::MirPrimitiveType::Byte => {
            matches!(value, Object::Bool(_))
                || matches!(value, Object::Float(_)) && tree_conversion().is_some()
        }
        fan_mir::MirPrimitiveType::Char => match value {
            Object::Str(_) => tree_conversion().is_some(),
            Object::Int(i) => !(0..=0x10FFFF).contains(i) && char::from_u32(*i as u32).is_some(),
            _ => false,
        },
        _ => false,
    };
    if divergent {
        Err(format!(
            "{source} -> {:?} 不在已验证的 tree/VM 一致转换子集，MIR 不选择任一宿主规则",
            target
        ))
    } else {
        Ok(())
    }
}

fn object_source_literal(value: &Object) -> String {
    match value {
        Object::Int(value) => value.to_string(),
        Object::Float(value) => value.to_string(),
        Object::Str(value) => format!(
            "\"{}\"",
            value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t")
        ),
        Object::Bool(true) => "真".to_string(),
        Object::Bool(false) => "假".to_string(),
        Object::Byte(value) => format!("__mir测试字节参数({value})"),
        Object::Char(value) if !matches!(value, '\\' | '\'' | '\n' | '\r' | '\t') => {
            format!("'{value}'")
        }
        Object::Array(array) => format!(
            "[{}]",
            array
                .elements()
                .iter()
                .map(object_source_literal)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Object::Dict(dict) => format!(
            "{{{}}}",
            dict.keys()
                .iter()
                .map(|key| format!(
                    "{}: {}",
                    object_source_literal(key),
                    object_source_literal(&dict.get(key).expect("字典键对应的值应存在"))
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Object::Nil => "空".to_string(),
        Object::Error(error) => {
            let error = error.borrow();
            assert!(
                error.code.is_empty()
                    && error.details.is_none()
                    && error.cause.is_none()
                    && error.stack.is_empty(),
                "只支持重建仅含消息的测试错误：{error:?}"
            );
            format!(
                "错误({})",
                object_source_literal(&Object::string(&error.message))
            )
        }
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
        MirInstructionKind::Stringify { operand } => {
            let result = instruction.result.unwrap();
            let operand = read_value(values, *operand)?;
            values.insert(result, Object::string(operand.inspect()));
        }
        MirInstructionKind::TypeTest { operand, target } => {
            let result = instruction.result.unwrap();
            let operand = read_value(values, *operand)?;
            let matched = fan_object::runtime_type_name(&operand) == target.runtime_kind();
            values.insert(result, Object::Bool(matched));
        }
        MirInstructionKind::TypeCast { operand, target } => {
            let result = instruction.result.unwrap();
            let operand = read_value(values, *operand)?;
            let source_kind = fan_object::runtime_type_name(&operand);
            let cast = if source_kind == target.runtime_kind() {
                (operand, true)
            } else {
                let inner = operand.unwrap_named();
                ensure_aligned_primitive_cast(&inner, *target)?;
                match fan_eval::convert_to_primitive_kind(&inner, target.runtime_kind()) {
                    Some(converted) => (converted, true),
                    None => (Object::Nil, false),
                }
            };
            values.insert(result, Object::tuple(vec![cast.0, Object::Bool(cast.1)]));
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
        MirInstructionKind::ArrayLiteral { elements } => {
            let result = instruction.result.unwrap();
            let elements = elements
                .iter()
                .map(|value| read_value(values, *value))
                .collect::<Result<Vec<_>, _>>()?;
            values.insert(result, Object::Array(fan_object::FanArray::new(elements)));
        }
        MirInstructionKind::DictLiteral { entries } => {
            let result = instruction.result.unwrap();
            let mut dict = fan_object::FanDict::new();
            for entry in entries {
                let key = read_value(values, entry.key)?;
                if !key.is_dict_key() {
                    return Err(format!("不支持的字典键类型 {}：{pos:?}", key.kind()));
                }
                let value = read_value(values, entry.value)?;
                dict.set(key, value);
            }
            values.insert(result, Object::Dict(dict));
        }
        MirInstructionKind::ArrayConcat { left, right } => {
            let result = instruction.result.unwrap();
            let left = read_value(values, *left)?;
            let right = read_value(values, *right)?;
            let Object::Array(left) = left.unwrap_named() else {
                return Err(format!(
                    "ArrayConcat 左操作数必须是数组，实际为 {}：{pos:?}",
                    left.kind()
                ));
            };
            let Object::Array(right) = right.unwrap_named() else {
                return Err(format!(
                    "ArrayConcat 右操作数必须是数组，实际为 {}：{pos:?}",
                    right.kind()
                ));
            };
            let mut elements = Vec::with_capacity(left.len() + right.len());
            elements.extend(left.elements().iter().cloned());
            elements.extend(right.elements().iter().cloned());
            values.insert(result, Object::Array(fan_object::FanArray::new(elements)));
        }
        MirInstructionKind::DictMerge { left, right } => {
            let result = instruction.result.unwrap();
            let left = read_value(values, *left)?;
            let right = read_value(values, *right)?;
            let Object::Dict(left) = left.unwrap_named() else {
                return Err(format!(
                    "DictMerge 左操作数必须是字典，实际为 {}：{pos:?}",
                    left.kind()
                ));
            };
            let Object::Dict(right) = right.unwrap_named() else {
                return Err(format!(
                    "DictMerge 右操作数必须是字典，实际为 {}：{pos:?}",
                    right.kind()
                ));
            };
            let mut merged = fan_object::FanDict::new();
            for key in left.keys() {
                if let Some(value) = left.get(&key) {
                    merged.set(key, value);
                }
            }
            for key in right.keys() {
                let value = right.get(&key).unwrap_or(Object::Nil);
                merged.set(key, value);
            }
            values.insert(result, Object::Dict(merged));
        }
        MirInstructionKind::ArrayLen { target } => {
            let result = instruction.result.unwrap();
            let target = read_value(values, *target)?;
            let len = match target.unwrap_named() {
                Object::Array(array) => array.len(),
                Object::Str(text) => text.chars().count(),
                Object::Dict(dict) => dict.len(),
                other => {
                    return Err(format!(
                        "当前测试 MIR 的 ArrayLen/ForEach 仅支持数组、字符串和字典，实际目标为 {}：{pos:?}",
                        other.kind()
                    ));
                }
            };
            values.insert(result, Object::Int(len as i64));
        }
        MirInstructionKind::Slice { target, low, high } => {
            let result = instruction.result.unwrap();
            let target = read_value(values, *target)?;
            let (len, container) = match &target {
                Object::Array(array) => (array.len() as i64, "数组"),
                Object::Str(string) => (string.chars().count() as i64, "字符串"),
                other => {
                    return Err(format!(
                        "Slice 一致子集要求普通数组或字符串，实际为 {}（Named/其他类型不支持）：{pos:?}",
                        other.kind()
                    ));
                }
            };
            let low = match low {
                Some(value) => match read_value(values, *value)? {
                    Object::Int(value) => value,
                    other => {
                        return Err(format!(
                            "切片下界在一致子集中必须是普通整数，实际为 {}：{pos:?}",
                            other.kind()
                        ));
                    }
                },
                None => 0,
            };
            let high = match high {
                Some(value) => match read_value(values, *value)? {
                    Object::Int(value) => value,
                    other => {
                        return Err(format!(
                            "切片上界在一致子集中必须是普通整数，实际为 {}：{pos:?}",
                            other.kind()
                        ));
                    }
                },
                None => len,
            };
            if low < 0 || high < 0 || low > high || high > len {
                return Err(format!(
                    "{container}切片 [{low}:{high}] 不在当前一致切片子集（长度 {len}）；Rust clamp 与文档/fan-go 严格越界规则尚未统一：{pos:?}"
                ));
            }
            let sliced = match &target {
                Object::Array(array) => {
                    let mut elements = Vec::with_capacity((high - low) as usize);
                    for index in low..high {
                        let value = array
                            .get(index as usize)
                            .ok_or_else(|| format!("数组切片位置 {index} 的元素不存在：{pos:?}"))?;
                        elements.push(value);
                    }
                    Object::array(elements)
                }
                Object::Str(string) => Object::string(
                    string
                        .chars()
                        .skip(low as usize)
                        .take((high - low) as usize)
                        .collect::<String>(),
                ),
                _ => unreachable!("target 种类已在计算长度时验证"),
            };
            values.insert(result, sliced);
        }
        MirInstructionKind::IterGet {
            target,
            index,
            role,
        } => {
            let result = instruction.result.unwrap();
            let target = read_value(values, *target)?;
            let index = read_value(values, *index)?;
            let Some(index) = index.as_int() else {
                return Err(format!(
                    "ForEach 位置必须是整数，实际为 {}：{pos:?}",
                    index.kind()
                ));
            };
            let value = match target.unwrap_named() {
                Object::Array(array) => {
                    let len = array.len();
                    let position = iteration_position(index, len, pos)?;
                    match role {
                        MirIterRole::FirstValue | MirIterRole::FirstKey => {
                            array.get(position).ok_or_else(|| {
                                format!("数组遍历位置 {position} 的元素不存在：{pos:?}")
                            })?
                        }
                        MirIterRole::Second => Object::Int(index),
                    }
                }
                Object::Str(text) => {
                    let chars: Vec<char> = text.chars().collect();
                    let position = iteration_position(index, chars.len(), pos)?;
                    match role {
                        MirIterRole::FirstValue | MirIterRole::FirstKey => {
                            Object::string(chars[position].to_string())
                        }
                        MirIterRole::Second => Object::Int(index),
                    }
                }
                Object::Dict(dict) => {
                    let keys = dict.keys();
                    let position = iteration_position(index, keys.len(), pos)?;
                    let key = keys[position].clone();
                    match role {
                        MirIterRole::FirstKey => key,
                        MirIterRole::FirstValue | MirIterRole::Second => {
                            dict.get(&key).unwrap_or(Object::Nil)
                        }
                    }
                }
                other => {
                    return Err(format!(
                        "当前测试 MIR 的 IterGet/ForEach 仅支持数组、字符串和字典，实际目标为 {}：{pos:?}",
                        other.kind()
                    ));
                }
            };
            values.insert(result, value);
        }
        MirInstructionKind::TupleCheckLen { target, expected } => {
            let target = read_value(values, *target)?;
            let Object::Tuple(elements) = &target else {
                return Err(format!(
                    "Tuple 解构要求普通 Tuple，实际目标为 {}：{pos:?}",
                    target.kind()
                ));
            };
            if elements.len() != *expected {
                return Err(format!(
                    "Tuple 解构长度必须恰好为 {expected}，实际为 {}：{pos:?}",
                    elements.len()
                ));
            }
        }
        MirInstructionKind::TupleGet { target, index } => {
            let result = instruction.result.unwrap();
            let target = read_value(values, *target)?;
            let Object::Tuple(elements) = &target else {
                return Err(format!(
                    "TupleGet 要求普通 Tuple，实际目标为 {}：{pos:?}",
                    target.kind()
                ));
            };
            let value = elements.get(*index as usize).cloned().ok_or_else(|| {
                format!(
                    "TupleGet 位置 {index} 越界，长度 {}：{pos:?}",
                    elements.len()
                )
            })?;
            values.insert(result, value);
        }
        MirInstructionKind::IndexGet { target, index } => {
            let result = instruction.result.unwrap();
            let target = read_value(values, *target)?;
            let index = read_value(values, *index)?;
            if let Object::Str(text) = target.unwrap_named() {
                let Some(index) = index.as_int() else {
                    return Err(format!(
                        "字符串下标必须是整数，实际为 {}：{pos:?}",
                        index.kind()
                    ));
                };
                let chars: Vec<char> = text.chars().collect();
                let len = chars.len();
                if index < 0 || index as usize >= len {
                    return Err(format!(
                        "字符串下标越界：长度 {len}，下标 {index}，读取位置 {pos:?}"
                    ));
                }
                values.insert(result, Object::Char(chars[index as usize]));
            } else {
                match index_container(&target, &index, pos, "读取")? {
                    IndexedContainer::Array { array, index } => {
                        let value = array
                            .get(index)
                            .ok_or_else(|| format!("数组下标 {index} 的元素不存在：{pos:?}"))?;
                        values.insert(result, value);
                    }
                    IndexedContainer::Dict(dict) => {
                        let value = dict.get(&index).unwrap_or(Object::Nil);
                        values.insert(result, value);
                    }
                }
            }
        }
        MirInstructionKind::IndexSet {
            target,
            index,
            value,
        } => {
            let target = read_value(values, *target)?;
            let index = read_value(values, *index)?;
            let value = read_value(values, *value)?;
            match index_container(&target, &index, pos, "写入")? {
                IndexedContainer::Array { array, index } => array.set(index, value),
                IndexedContainer::Dict(mut dict) => dict.set(index, value),
            }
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

fn iteration_position(index: i64, len: usize, pos: fan_ast::Position) -> Result<usize, String> {
    if index < 0 || index as usize >= len {
        return Err(format!(
            "ForEach 位置越界：长度 {len}，位置 {index}，读取位置 {pos:?}"
        ));
    }
    Ok(index as usize)
}

enum IndexedContainer {
    Array {
        array: fan_object::FanArray,
        index: usize,
    },
    Dict(fan_object::FanDict),
}

fn index_container(
    target: &Object,
    index: &Object,
    pos: fan_ast::Position,
    operation: &str,
) -> Result<IndexedContainer, String> {
    let target = target.unwrap_named();
    match target {
        Object::Array(array) => {
            let Some(index) = index.as_int() else {
                return Err(format!(
                    "数组下标必须是整数，实际为 {}：{pos:?}",
                    index.kind()
                ));
            };
            let len = array.len();
            if index < 0 || index as usize >= len {
                return Err(format!(
                    "数组下标越界：长度 {len}，下标 {index}，{operation}位置 {pos:?}"
                ));
            }
            Ok(IndexedContainer::Array {
                array: array.clone(),
                index: index as usize,
            })
        }
        Object::Dict(dict) => {
            if !index.is_dict_key() {
                return Err(format!(
                    "不支持的字典键类型 {}：{operation}位置 {pos:?}",
                    index.kind()
                ));
            }
            Ok(IndexedContainer::Dict(dict.clone()))
        }
        other => Err(format!(
            "当前测试 MIR 不支持该下标{operation}：数组和字典可读写，字符串仅可读取；实际目标为 {}：{pos:?}",
            other.kind()
        )),
    }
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
