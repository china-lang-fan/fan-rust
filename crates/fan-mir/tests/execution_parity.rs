mod support;

use fan_hir::{Access, Resolution};
use fan_mir::MirInstructionKind;
use support::*;

#[test]
fn 算术声明赋值和短路值与三种参考引擎一致() {
    let source = "\
定义 函数 f(任意 x)
    变量 y = x 加 2 乘 3
    y = y 减 4
    返回 y
结束
";
    assert_eq!(assert_i64_parity(source, &[5]), 7);

    let source = "\
定义 函数 f(任意 x, 任意 y)
    如果 x 且 y 或 假 那么
        返回 1
    否则
        返回 0
    结束
结束
";
    for (x, y, expected) in [(true, true, 1), (true, false, 0), (false, true, 0)] {
        let result = assert_object_parity(source, &[Object::Bool(x), Object::Bool(y)]);
        assert_eq!(result, Object::Int(expected));
    }
}

#[test]
fn 条件分支和提前返回不执行后续continuation() {
    let source = "\
定义 函数 f(任意 x)
    如果 x 大于 0 那么
        返回 1
        x = 100
    否则如果 x 等于 0 那么
        返回 2
    否则
        返回 3
    结束
    x = 99
    返回 x
结束
";
    assert_eq!(assert_i64_parity(source, &[1]), 1);
    assert_eq!(assert_i64_parity(source, &[0]), 2);
    assert_eq!(assert_i64_parity(source, &[-1]), 3);

    let source = "\
定义 函数 f(任意 x)
    当 x 大于 0 循环
        返回 x
        x = 0
    结束
    返回 0
结束
";
    assert_eq!(assert_i64_parity(source, &[7]), 7);

    let empty_return = "\
定义 函数 f(任意 x)
    如果 x 等于 1 那么
        返回
    结束
    返回 0
结束
";
    assert_eq!(
        assert_object_parity(empty_return, &[Object::Int(1)]),
        Object::Nil
    );
    assert_eq!(assert_i64_parity(empty_return, &[0]), 0);
}

#[test]
fn while和repeat的实际循环结果与三种参考引擎一致() {
    let while_source = "\
定义 函数 f(任意 n)
    变量 合计 = 0
    当 n 大于 0 循环
        合计 = 合计 加 n
        n = n 减 1
    结束
    返回 合计
结束
";
    assert_eq!(assert_i64_parity(while_source, &[5]), 15);
    assert_eq!(assert_i64_parity(while_source, &[0]), 0);

    let repeat_source = "\
定义 函数 f(任意 n)
    变量 合计 = 0
    重复
        合计 = 合计 加 n
        n = n 减 1
    直到 n 小于等于 0
    结束
    返回 合计
结束
";
    assert_eq!(assert_i64_parity(repeat_source, &[3]), 6);
}

#[test]
fn times继续先递减且break直接退出() {
    let continue_source = "\
定义 函数 f(任意 n)
    变量 轮 = 0
    变量 合计 = 0
    重复 n 次
        轮 = 轮 加 1
        如果 轮 等于 2 那么
            继续
        结束
        合计 = 合计 加 1
    结束
    返回 合计
结束
";
    assert_eq!(assert_i64_parity(continue_source, &[5]), 4);
    assert_eq!(assert_i64_parity(continue_source, &[1]), 1);
    assert_eq!(assert_i64_parity(continue_source, &[0]), 0);
    assert_eq!(assert_i64_parity(continue_source, &[-3]), 0);

    let break_source = "\
定义 函数 f(任意 n)
    变量 轮 = 0
    重复 n 次
        轮 = 轮 加 1
        如果 轮 等于 3 那么
            跳出
        结束
    结束
    返回 轮
结束
";
    assert_eq!(assert_i64_parity(break_source, &[6]), 3);
}

#[test]
fn times内提前返回和混合嵌套结果与三种参考引擎一致() {
    let source = "\
定义 函数 f(任意 n)
    重复 n 次
        如果 n 等于 4 那么
            返回 40
        结束
    结束
    返回 0
结束
";
    assert_eq!(assert_i64_parity(source, &[4]), 40);
    assert_eq!(assert_i64_parity(source, &[2]), 0);

    let nested = "\
定义 函数 f(任意 n)
    变量 合计 = 0
    重复 2 次
        变量 项 = n
        当 项 大于 0 循环
            如果 项 等于 2 那么
                跳出
            结束
            合计 = 合计 加 项
            项 = 项 减 1
        结束
        继续
        合计 = 1000
    结束
    返回 合计
结束
";
    assert_eq!(assert_i64_parity(nested, &[4]), 14);
}

#[test]
fn 重复执行不共享状态且外部名字和调用明确失败() {
    let source = "\
定义 函数 f(任意 x)
    变量 y = x 加 1
    返回 y
结束
";
    let first = assert_object_parity(source, &[Object::Int(4)]);
    let second = assert_object_parity(source, &[Object::Int(4)]);
    assert_eq!(first, second);
    assert_eq!(first, Object::Int(5));

    let global = lower_source("定义 函数 f(任意 x)\n返回 外部值\n结束\n");
    let error = execute(&global, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("运行时全局"), "{error}");

    let mut captured = lower_source("定义 函数 f(任意 x)\n返回 x\n结束\n");
    let binding = captured.functions[0].params[0].binding;
    let reference = captured.bindings.references.first_mut().unwrap();
    reference.resolution = Resolution::Resolved {
        binding,
        access: Access::Read,
        captured: true,
    };
    let error = execute(&captured, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("不支持捕获引用"), "{error}");

    let mut call = lower_source("定义 函数 f(任意 x)\n返回 x\n结束\n");
    let param_value = call.functions[0].params[0].value;
    {
        let function = call.functions.first_mut().unwrap();
        let instruction = function.blocks[0]
            .instructions
            .iter_mut()
            .find(|instruction| matches!(instruction.kind, MirInstructionKind::Load { .. }))
            .unwrap();
        let MirInstructionKind::Load { reference } = instruction.kind else {
            unreachable!();
        };
        instruction.kind = MirInstructionKind::Call {
            reference,
            target: None,
            args: vec![param_value],
        };
    }
    let error = execute(&call, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("未链接/动态 Call"), "{error}");

    let instruction = call.functions[0].blocks[0]
        .instructions
        .iter_mut()
        .find(|instruction| matches!(instruction.kind, MirInstructionKind::Call { .. }))
        .unwrap();
    instruction.kind = MirInstructionKind::IndirectCall {
        callee: param_value,
        args: vec![param_value],
    };
    let error = execute(&call, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("IndirectCall"), "{error}");
}

#[test]
fn phi缺少实际前驱和死循环均明确报错() {
    let mut module = lower_source("定义 函数 f(任意 x, 任意 y)\n返回 x 且 y\n结束\n");
    let phi = module.functions[0]
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.instructions)
        .find(|instruction| matches!(instruction.kind, MirInstructionKind::Phi { .. }))
        .unwrap();
    let MirInstructionKind::Phi { inputs } = &mut phi.kind else {
        unreachable!();
    };
    assert_eq!(inputs.len(), 2);
    inputs.clear();
    let error = execute(&module, vec![Object::Bool(true), Object::Bool(false)]).unwrap_err();
    assert!(error.contains("缺少来自前驱块"), "{error}");

    let infinite = lower_source("定义 函数 f(任意 x)\n当 真 循环\nx = 1\n结束\n结束\n");
    let error = execute(&infinite, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("执行超过"), "{error}");
}

#[test]
fn 普通调用直接递归和互递归与参考引擎一致() {
    let helper = "\
定义 函数 f(任意 x)
    返回 g(x) 加 1
结束
定义 函数 g(任意 x)
    返回 x 乘 2
结束
";
    assert_eq!(assert_i64_parity(helper, &[5]), 11);
    let module = lower_source(helper);
    assert_eq!(
        execute_named(&module, Some("g"), vec![Object::Int(3), Object::Int(4)]).unwrap_err(),
        "参数数量不符：函数 g 需要 1，实际 2"
    );
    assert_eq!(
        execute_named(&module, Some("g"), vec![Object::Int(3)]).unwrap(),
        Object::Int(6)
    );

    let factorial = "\
定义 函数 f(任意 n)
    如果 n 小于等于 1 那么
        返回 1
    结束
    返回 n 乘 f(n 减 1)
结束
";
    assert_eq!(assert_i64_parity(factorial, &[5]), 120);
    assert_eq!(assert_i64_parity(factorial, &[0]), 1);

    let mutual = "\
定义 函数 f(任意 n)
    如果 n 等于 0 那么
        返回 真
    结束
    返回 g(n 减 1)
结束
定义 函数 g(任意 n)
    如果 n 等于 0 那么
        返回 假
    结束
    返回 f(n 减 1)
结束
";
    for n in [0, 1, 2, 3, 10] {
        assert_eq!(
            assert_object_parity(mutual, &[Object::Int(n)]),
            Object::Bool(n % 2 == 0)
        );
    }
}

#[test]
fn 被调函数参数错误和无限递归明确失败() {
    let wrong_arity = "\
定义 函数 f(任意 x)
    返回 g(x)
结束
定义 函数 g(任意 x, 任意 y)
    返回 x 加 y
结束
";
    let module = lower_source(wrong_arity);
    let error = execute(&module, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
    assert!(error.contains("g"), "{error}");

    let infinite = "\
定义 函数 f(任意 x)
    返回 f(x)
结束
";
    let module = lower_source(infinite);
    let error = execute(&module, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("调用深度超过"), "{error}");
    let repeated = execute(&module, vec![Object::Int(1)]).unwrap_err();
    assert_eq!(error, repeated);
}

#[test]
fn 非布尔branch和参数数量错误不panic() {
    let module = lower_source("定义 函数 f(任意 x)\n如果 x 那么\n返回 1\n结束\n返回 0\n结束\n");
    let error = execute(&module, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("必须是 Bool"), "{error}");
    let error = execute(&module, vec![]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
}
