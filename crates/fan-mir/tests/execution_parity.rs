mod support;

use fan_hir::{Access, Resolution};
use fan_mir::{MirInstructionKind, MirTerminator};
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
    返回 -1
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
fn 空函数体返回nil而非空自然结束不进入执行对拍() {
    let empty_body = "定义 函数 f()\n结束\n";
    assert_eq!(assert_object_parity(empty_body, &[]), Object::Nil);

    let explicit_empty_return = "定义 函数 f()\n返回\n结束\n";
    assert_eq!(
        assert_object_parity(explicit_empty_return, &[]),
        Object::Nil
    );

    for source in [
        "定义 函数 f()\n变量 x = 1\n结束\n",
        "定义 函数 f()\n1\n结束\n",
        "定义 函数 f()\n变量 x = 0\nx = 2\n结束\n",
    ] {
        assert!(lower_source_should_fail(source, "非空函数体自然结束"));
    }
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
            args: vec![fan_mir::MirCallArg {
                value: param_value,
                spread: false,
            }],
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

    let infinite = lower_source("定义 函数 f(任意 x)\n当 真 循环\nx = 1\n结束\n返回 0\n结束\n");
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
fn switch候选guard默认和落空与参考引擎一致() {
    let source = "\
定义 函数 f(任意 x)
    变量 结果 = 0
    判断 x
    为 1 则
        结果 = 10
    为 2、3 则
        结果 = 20
    当 x 大于 3 则
        结果 = 30
    其他
        结果 = 40
    结束
    返回 结果
结束
";
    for (x, expected) in [(1, 10), (2, 20), (3, 20), (5, 30), (0, 40)] {
        assert_eq!(assert_i64_parity(source, &[x]), expected);
    }

    let no_default = "\
定义 函数 f(任意 x)
    判断 x
    为 1 则
        x = 10
    当 x 大于 100 则
        x = 20
    结束
    返回 x 加 1
结束
";
    assert_eq!(assert_i64_parity(no_default, &[1]), 11);
    assert_eq!(assert_i64_parity(no_default, &[2]), 3);

    let guards_only = "\
定义 函数 f(任意 x)
    判断
    当 x 小于 0 则
        返回 -1
    当 x 等于 0 则
        返回 0
    其他
        返回 1
    结束
    返回 2
结束
";
    assert_eq!(assert_i64_parity(guards_only, &[-4]), -1);
    assert_eq!(assert_i64_parity(guards_only, &[0]), 0);
    assert_eq!(assert_i64_parity(guards_only, &[9]), 1);
}

#[test]
fn switch分支局部状态提前return和外层循环跳转与参考引擎一致() {
    let locals = "\
定义 函数 f(任意 x)
    变量 结果 = 0
    判断 x
    为 1 则
        变量 名称 = 10
        结果 = 名称
    为 2 则
        变量 名称 = 20
        结果 = 名称
    其他
        结果 = 30
    结束
    返回 结果
结束
";
    assert_eq!(assert_i64_parity(locals, &[1]), 10);
    assert_eq!(assert_i64_parity(locals, &[2]), 20);
    assert_eq!(assert_i64_parity(locals, &[9]), 30);

    let returns = "\
定义 函数 f(任意 x)
    判断 x
    为 1 则
        返回 11
        x = 100
    其他
        返回 22
    结束
    返回 0
结束
";
    assert_eq!(assert_i64_parity(returns, &[1]), 11);
    assert_eq!(assert_i64_parity(returns, &[2]), 22);

    let continue_in_switch = "\
定义 函数 f(任意 x)
    变量 合计 = 0
    当 x 大于 0 循环
        x = x 减 1
        判断 x
        为 3 则
            继续
        结束
        合计 = 合计 加 1
    结束
    返回 合计
结束
";
    assert_eq!(assert_i64_parity(continue_in_switch, &[5]), 4);

    let break_in_switch = "\
定义 函数 f(任意 x)
    变量 合计 = 0
    当 x 大于 0 循环
        x = x 减 1
        判断 x
        为 2 则
            跳出
        结束
        合计 = 合计 加 1
    结束
    返回 合计
结束
";
    assert_eq!(assert_i64_parity(break_in_switch, &[5]), 2);
}

#[test]
fn switch重复执行和非布尔guard不泄漏状态() {
    let source = "\
定义 函数 f(任意 x)
    判断 x
    为 1 则
        返回 10
    其他
        返回 20
    结束
    返回 30
结束
";
    let module = lower_source(source);
    for _ in 0..2 {
        assert_eq!(
            execute(&module, vec![Object::Int(1)]).unwrap(),
            Object::Int(10)
        );
        assert_eq!(
            execute(&module, vec![Object::Int(2)]).unwrap(),
            Object::Int(20)
        );
    }

    let invalid = lower_source("定义 函数 f(任意 x)\n判断\n当 x 则\n返回 1\n结束\n返回 0\n结束\n");
    let error = execute(&invalid, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("必须是 Bool"), "{error}");
}

#[test]
fn switch递归调用保持各帧subject和局部状态隔离() {
    let source = "\
定义 函数 f(任意 n)
    判断 n
    为 0 则
        返回 0
    为 1 则
        返回 1
    其他
        变量 本层 = n
        返回 本层 加 f(n 减 1)
    结束
    返回 0
结束
";
    for (n, expected) in [(0, 0), (1, 1), (4, 10), (6, 21)] {
        assert_eq!(assert_i64_parity(source, &[n]), expected);
    }

    let module = lower_source(source);
    for _ in 0..2 {
        assert_eq!(
            execute(&module, vec![Object::Int(5)]).unwrap(),
            Object::Int(15)
        );
    }
}

#[test]
fn 局部复合赋值和前后缀update与参考引擎一致() {
    let compound = "\
定义 函数 f(任意 x)
    x += 8
    x -= 3
    x *= 2
    x /= 5
    返回 x
结束
";
    for (x, expected) in [(0, 2), (4, 3), (17, 8), (-7, 0)] {
        assert_eq!(assert_i64_parity(compound, &[x]), expected);
    }

    let updates = "\
定义 函数 f(任意 x)
    变量 后缀旧值 = x++
    变量 前缀新值 = ++x
    x--
    --x
    返回 后缀旧值 乘 1000000 加 前缀新值 乘 10000 加 x
结束
";
    assert_eq!(assert_i64_parity(updates, &[10]), 10_000_000 + 120_000 + 10);
    assert_eq!(
        assert_i64_parity(updates, &[-3]),
        -3_000_000 + (-10_000) - 3
    );

    let nested = "\
定义 函数 f(任意 x)
    x += x++
    返回 x
结束
";
    for (x, expected) in [(1, 2), (10, 20), (-4, -8), (0, 0)] {
        assert_eq!(assert_i64_parity(nested, &[x]), expected);
    }

    let binary = "\
定义 函数 f(任意 x)
    变量 旧值 = x++
    变量 合计 = 旧值 乘 100 加 ++x
    返回 合计 乘 100 加 x
结束
";
    assert_eq!(assert_i64_parity(binary, &[5]), 50_707);
    assert_eq!(assert_i64_parity(binary, &[8]), 81_010);
}

#[test]
fn 读改写在分支循环和重复执行中保持状态() {
    let source = "\
定义 函数 f(任意 n)
    变量 合计 = 0
    当 n 大于 0 循环
        n--
        判断 n
        为 3、1 则
            合计 += 10
        为 2 则
            合计 -= 1
        其他
            合计++
        结束
    结束
    返回 合计
结束
";
    assert_eq!(assert_i64_parity(source, &[5]), 21);
    assert_eq!(assert_i64_parity(source, &[1]), 1);
    assert_eq!(assert_i64_parity(source, &[0]), 0);

    let module = lower_source(source);
    for _ in 0..2 {
        assert_eq!(
            execute(&module, vec![Object::Int(5)]).unwrap(),
            Object::Int(21)
        );
        assert_eq!(
            execute(&module, vec![Object::Int(1)]).unwrap(),
            Object::Int(1)
        );
    }
}

#[test]
fn 读改写在直接递归各帧独立计算() {
    let source = "\
定义 函数 f(任意 n)
    如果 n 小于等于 1 那么
        返回 n
    结束
    变量 本层 = n
    本层++
    返回 本层 加 f(n 减 1)
结束
";
    for (n, expected) in [(0, 0), (1, 1), (4, 13), (6, 26)] {
        assert_eq!(assert_i64_parity(source, &[n]), expected);
    }
}

#[test]
fn 一致范围内数组切片与参考引擎一致() {
    let source = "\
定义 函数 f()
    变量 xs = [0, 1, 2, 3]
    变量 完整 = xs[:]
    变量 区间 = xs[1:3]
    变量 到尾 = xs[2:]
    变量 从头 = xs[:2]
    完整[1] = 9
    返回 [完整, 区间, 到尾, 从头, xs]
结束
";
    assert_object_parity(source, &[]);

    let empty = "\
定义 函数 f()
    变量 xs = []
    返回 [xs[:], xs[0:0], xs[0:], xs[:0]]
结束
";
    assert_object_parity(empty, &[]);

    let shared = "\
定义 函数 f()
    变量 元素 = [1]
    变量 xs = [元素, 2]
    变量 ys = xs[:]
    元素[0] = 9
    ys[1] = 8
    返回 [xs, ys]
结束
";
    assert_object_parity(shared, &[]);

    let order = "\
定义 函数 f()
    变量 log = [\"\"]
    变量 xs = [0, 1, 2, 3]
    变量 out = mark(xs, \"t\", log)[mark(1, \"l\", log):mark(3, \"h\", log)]
    返回 [out, log[0]]
结束
定义 函数 mark(任意 value, 任意 label, 任意 log)
    log[0] = log[0] 加 label
    返回 value
结束
";
    assert_object_parity(order, &[]);

    let control = "\
定义 函数 f(任意 n)
    变量 total = 0
    当 n 大于 0 循环
        变量 xs = [n, n 加 1, n 加 2]
        total = total 加 g(xs[0:2])
        n--
    结束
    返回 total
结束
定义 函数 g(任意 xs)
    变量 total = 0
    遍历 xs 中的 x
        total = total 加 x
    结束
    返回 total
结束
";
    for n in [0, 3] {
        assert_object_parity(control, &[Object::Int(n)]);
    }

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        变量 xs = [7, 8]
        返回 xs[0:2]
    结束
    返回 f(n 减 1)
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let args = vec![Object::Int(n)];
        let expected = assert_object_parity(recursive, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }

    let bounds =
        lower_source("定义 函数 f(任意 xs, 任意 low, 任意 high)\n返回 xs[low:high]\n结束\n");
    for (low, high) in [(-1, 1), (2, 1), (0, 4), (4, 4)] {
        let error = execute(
            &bounds,
            vec![
                Object::array(vec![Object::Int(1), Object::Int(2), Object::Int(3)]),
                Object::Int(low),
                Object::Int(high),
            ],
        )
        .unwrap_err();
        assert!(error.contains("不在当前一致切片子集"), "{error}");
    }
    let error = execute(
        &bounds,
        vec![
            Object::array(vec![Object::Int(1)]),
            Object::Float(0.0),
            Object::Int(1),
        ],
    )
    .unwrap_err();
    assert!(error.contains("普通整数"), "{error}");
    let error = execute(
        &bounds,
        vec![
            Object::named("命名数组", Object::array(vec![Object::Int(1)])),
            Object::Int(0),
            Object::Int(1),
        ],
    )
    .unwrap_err();
    assert!(error.contains("普通数组"), "{error}");
    let error = execute(
        &bounds,
        vec![
            Object::array(vec![Object::Int(1)]),
            Object::named("命名整数", Object::Int(0)),
            Object::Int(1),
        ],
    )
    .unwrap_err();
    assert!(error.contains("普通整数"), "{error}");
}

#[test]
fn 一致范围内字符串切片按unicode字符与参考引擎一致() {
    let source = "\
定义 函数 f()
    变量 s = \"a凡🦀b\"
    返回 [s[:], s[1:3], s[2:], s[:2], s[2:2]]
结束
";
    assert_object_parity(source, &[]);

    let empty = "定义 函数 f()\n变量 s = \"\"\n返回 [s[:], s[0:0], s[0:], s[:0]]\n结束\n";
    assert_object_parity(empty, &[]);

    let ascii = "定义 函数 f(任意 s)\n返回 s[1:4]\n结束\n";
    assert_eq!(
        assert_object_parity(ascii, &[Object::string("abcd")]),
        Object::string("bcd")
    );

    let order = "\
定义 函数 f()
    变量 log = [\"\"]
    变量 s = \"a凡🦀b\"
    变量 out = mark(s, \"t\", log)[mark(1, \"l\", log):mark(3, \"h\", log)]
    返回 [out, log[0]]
结束
定义 函数 mark(任意 value, 任意 label, 任意 log)
    log[0] = log[0] 加 label
    返回 value
结束
";
    assert_object_parity(order, &[]);

    let recursive = "\
定义 函数 f(整数 n, 字符串 s) -> 字符串
    如果 n 小于等于 0 那么
        返回 s[1:3]
    结束
    返回 f(n 减 1, s)
结束
";
    let module = lower_source(recursive);
    let text = Object::string("a凡🦀b");
    for n in [0, 2] {
        let args = vec![Object::Int(n), text.clone()];
        let expected = assert_object_parity(recursive, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }

    let bounds = lower_source("定义 函数 f(任意 s, 任意 low, 任意 high)\n返回 s[low:high]\n结束\n");
    for (low, high) in [(-1, 1), (3, 2), (0, 5), (5, 5)] {
        let error = execute(
            &bounds,
            vec![text.clone(), Object::Int(low), Object::Int(high)],
        )
        .unwrap_err();
        assert!(error.contains("字符串切片"), "{error}");
        assert!(error.contains("不在当前一致切片子集"), "{error}");
    }

    let error = execute(&bounds, vec![text.clone(), Object::Byte(1), Object::Int(3)]).unwrap_err();
    assert!(error.contains("普通整数"), "{error}");

    let error = execute(
        &bounds,
        vec![
            Object::named("命名文本", text),
            Object::Int(1),
            Object::Int(3),
        ],
    )
    .unwrap_err();
    assert!(error.contains("普通数组或字符串"), "{error}");

    let error = execute(
        &bounds,
        vec![Object::dict(), Object::Int(0), Object::Int(0)],
    )
    .unwrap_err();
    assert!(error.contains("普通数组或字符串"), "{error}");
}

#[test]
fn 带标签函数只执行函数体且与参考引擎一致() {
    let source = "\
@测试(1, 说明 = \"示例\")
定义 函数 f(任意 x)
    返回 x 加 1
结束
";
    let module = lower_source(source);
    assert_eq!(module.functions[0].tags.len(), 1);
    for x in [0, 4] {
        let args = vec![Object::Int(x)];
        let expected = assert_object_parity(source, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }
}

#[test]
fn 八种基本固定参数与参考引擎一致且重复执行检查() {
    let source = "\
定义 函数 f(整数 i, 小数 d, 字符串 s, 布尔 b, 数组 a, 字典 m, 字节 y, 字符 c)
    返回 [i, d, s, b, a, m, y, c]
结束
";
    let module = lower_source(source);
    let base = vec![
        Object::Int(7),
        Object::Float(1.25),
        Object::string("凡"),
        Object::Bool(true),
        Object::array(vec![Object::Int(1), Object::Int(2)]),
        Object::Dict(fan_object::FanDict::new()),
        Object::Byte(7),
        Object::Char('凡'),
    ];
    for byte in [Object::Byte(7), Object::Int(0), Object::Int(255)] {
        let mut args = base.clone();
        args[6] = byte;
        let expected = assert_object_parity(source, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }

    let recursive = "\
定义 函数 f(整数 n, 字符串 s)
    如果 n 小于等于 0 那么
        返回 s
    结束
    返回 f(n 减 1, s)
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let args = vec![Object::Int(n), Object::string("ok")];
        let expected = assert_object_parity(recursive, &args);
        assert_eq!(execute(&module, args).unwrap(), expected);
    }

    let variadic = "\
定义 函数 f(整数 n, 任意... 其余)
    返回 [n, 其余]
结束
";
    for n in [0, 3] {
        assert_object_parity(
            variadic,
            &[
                Object::Int(n),
                Object::string("不检查 rest 元素"),
                Object::Bool(false),
            ],
        );
    }
}

#[test]
fn 基本参数错误在入口和每次直接call前明确失败() {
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
        let module = lower_source(&source);
        let error = execute(&module, vec![Object::Nil]).unwrap_err();
        assert!(error.contains("类型不匹配"), "{type_name}: {error}");
    }

    let byte = lower_source("定义 函数 f(字节 x)\n返回 x\n结束\n");
    for value in [-1, 256] {
        let error = execute(&byte, vec![Object::Int(value)]).unwrap_err();
        assert!(error.contains("字节超出范围"), "{value}: {error}");
    }

    let nested = lower_source(
        "\
定义 函数 f(整数 n, 任意 x)
    如果 n 小于等于 0 那么
        返回 g(x)
    结束
    返回 f(n 减 1, n)
结束
定义 函数 g(字符串 s)
    返回 s
结束
",
    );
    let error = execute(&nested, vec![Object::Int(1), Object::string("ok")]).unwrap_err();
    assert!(error.contains("调用 g 时参数类型无效"), "{error}");
    assert!(error.contains("声明为 字符串"), "{error}");

    let recursive = lower_source(
        "\
定义 函数 f(整数 n)
    如果 n 等于 0 那么
        返回 f(\"不是整数\")
    结束
    返回 n
结束
",
    );
    let error = execute(&recursive, vec![Object::Int(0)]).unwrap_err();
    assert!(error.contains("调用 f 时参数类型无效"), "{error}");

    let arity = lower_source("定义 函数 f(整数 x, 整数 y)\n返回 x\n结束\n");
    let error = execute(&arity, vec![Object::Nil]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
    assert!(!error.contains("类型不匹配"), "{error}");

    let variadic = lower_source(
        "\
定义 函数 f(任意 x)
    返回 g(x, 1, 2)
结束
定义 函数 g(整数 n, 任意... 其余)
    返回 n
结束
",
    );
    let error = execute(&variadic, vec![Object::string("bad")]).unwrap_err();
    assert!(error.contains("调用 g 时参数类型无效"), "{error}");
    assert!(error.contains("声明为 整数"), "{error}");

    let named = lower_source("定义 函数 f(整数 x)\n返回 x\n结束\n");
    let error = execute(&named, vec![Object::named("状态", Object::Int(1))]).unwrap_err();
    assert!(error.contains("Named 包装"), "{error}");

    let mut unknown = lower_source("定义 函数 f(整数 x)\n返回 x\n结束\n");
    unknown.functions[0].params[0].type_name = "状态".to_string();
    let error = execute(&unknown, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("不在受限基本类型检查子集"), "{error}");

    let mut unknown_variadic =
        lower_source("定义 函数 f(任意 首项, 任意... 其余)\n返回 其余\n结束\n");
    unknown_variadic.functions[0].params[1].type_name = "状态".to_string();
    let error = execute(&unknown_variadic, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("rest"), "{error}");
    assert!(error.contains("不在受限基本类型检查子集"), "{error}");
}

#[test]
fn 基本类型化variadic逐元素检查并与参考引擎一致() {
    for (type_name, value) in [
        ("整数", Object::Int(1)),
        ("小数", Object::Float(1.5)),
        ("字符串", Object::string("凡")),
        ("布尔", Object::Bool(true)),
        ("数组", Object::array(vec![Object::Int(1)])),
        ("字典", Object::Dict(fan_object::FanDict::new())),
        ("字符", Object::Char('凡')),
        ("字节", Object::Byte(7)),
    ] {
        let source = format!("定义 函数 f({type_name}... xs)\n返回 xs\n结束\n");
        assert_object_parity(&source, &[value]);
    }

    let byte_source = "定义 函数 f(字节... xs)\n返回 xs\n结束\n";
    for args in [
        vec![],
        vec![Object::Int(0), Object::Byte(7), Object::Int(255)],
    ] {
        assert_object_parity(byte_source, &args);
    }

    let source = "\
定义 函数 f(整数 n, 整数... xs)
    如果 n 小于等于 0 那么
        返回 xs
    结束
    返回 f(n 减 1, ...xs)
结束
";
    let module = lower_source(source);
    for n in [0, 1, 3] {
        let args = vec![Object::Int(n), Object::Int(7), Object::Int(8)];
        let expected = assert_object_parity(source, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }
}

#[test]
fn 类型化variadic错误在打包和函数体前明确失败() {
    let source = lower_source("定义 函数 f(整数... xs)\n返回 xs\n结束\n");
    let error = execute(
        &source,
        vec![Object::Int(1), Object::string("bad"), Object::Int(3)],
    )
    .unwrap_err();
    assert!(error.contains("rest 元素 1"), "{error}");
    assert!(error.contains("声明为 整数"), "{error}");

    let byte = lower_source("定义 函数 f(字节... xs)\n返回 xs\n结束\n");
    let error = execute(&byte, vec![Object::Byte(1), Object::Int(256)]).unwrap_err();
    assert!(error.contains("rest 元素 1"), "{error}");
    assert!(error.contains("字节超出范围"), "{error}");

    let named = execute(&source, vec![Object::named("状态", Object::Int(1))]).unwrap_err();
    assert!(named.contains("rest 元素 0"), "{named}");
    assert!(named.contains("Named 包装"), "{named}");

    let recursive = lower_source(
        "\
定义 函数 f(整数 n, 整数... xs)
    如果 n 等于 0 那么
        返回 f(n, \"bad\")
    结束
    返回 xs
结束
",
    );
    let error = execute(&recursive, vec![Object::Int(0)]).unwrap_err();
    assert!(error.contains("调用 f 时参数类型无效"), "{error}");
    assert!(error.contains("rest 元素 0"), "{error}");

    let arity = lower_source("定义 函数 f(整数 n, 整数... xs)\n返回 xs\n结束\n");
    let error = execute(&arity, vec![]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
    assert!(!error.contains("类型不匹配"), "{error}");
}

#[test]
fn 基本单值返回类型与参考引擎一致且重复执行检查() {
    for (type_name, value) in [
        ("整数", Object::Int(1)),
        ("小数", Object::Float(1.5)),
        ("字符串", Object::string("凡")),
        ("布尔", Object::Bool(true)),
        ("数组", Object::array(vec![Object::Int(1)])),
        ("字典", Object::Dict(fan_object::FanDict::new())),
        ("字符", Object::Char('凡')),
        ("字节", Object::Byte(7)),
    ] {
        let source = format!("定义 函数 f(任意 x) -> {type_name}\n返回 x\n结束\n");
        assert_object_parity(&source, &[value]);
    }

    let byte = "定义 函数 f(任意 x) -> 字节\n返回 x\n结束\n";
    for value in [Object::Int(0), Object::Int(255)] {
        assert_object_parity(byte, &[value]);
    }

    let control_flow = "\
定义 函数 f(整数 n) -> 整数
    如果 n 小于 0 那么
        返回 0 减 1
    结束
    当 n 大于 0 循环
        如果 n 等于 2 那么
            返回 20
        结束
        n = n 减 1
    结束
    返回 n
结束
";
    let module = lower_source(control_flow);
    for n in [-1, 0, 1, 2, 4] {
        let args = vec![Object::Int(n)];
        let expected = assert_object_parity(control_flow, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }

    let recursive = "\
定义 函数 f(整数 n, 整数 x) -> 整数
    如果 n 等于 0 那么
        返回 x
    结束
    返回 f(n 减 1, x)
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let args = vec![Object::Int(n), Object::Int(9)];
        let expected = assert_object_parity(recursive, &args);
        assert_eq!(execute(&module, args).unwrap(), expected);
    }
}

#[test]
fn 基本返回错误在写回调用方前明确失败() {
    for type_name in [
        "整数",
        "小数",
        "字符串",
        "布尔",
        "数组",
        "字典",
        "字符",
        "字节",
    ] {
        let source = format!("定义 函数 f(任意 x) -> {type_name}\n返回 x\n结束\n");
        let module = lower_source(&source);
        let error = execute(&module, vec![Object::Nil]).unwrap_err();
        assert!(error.contains("第 1 个返回值"), "{type_name}: {error}");
        assert!(error.contains("类型不匹配"), "{type_name}: {error}");
    }

    let byte = lower_source("定义 函数 f(任意 x) -> 字节\n返回 x\n结束\n");
    for value in [-1, 256] {
        let error = execute(&byte, vec![Object::Int(value)]).unwrap_err();
        assert!(error.contains("字节超出范围"), "{value}: {error}");
    }

    let named = execute(
        &lower_source("定义 函数 f(任意 x) -> 整数\n返回 x\n结束\n"),
        vec![Object::named("状态", Object::Int(1))],
    )
    .unwrap_err();
    assert!(named.contains("第 1 个返回值"), "{named}");
    assert!(named.contains("Named 包装"), "{named}");

    let empty = lower_source(
        "\
定义 函数 f(布尔 x) -> 整数
    如果 x 那么
        返回
    结束
    返回 1
结束
",
    );
    let error = execute(&empty, vec![Object::Bool(true)]).unwrap_err();
    assert!(error.contains("第 1 个返回值"), "{error}");
    assert!(error.contains("声明为 整数"), "{error}");

    assert!(lower_source_should_fail(
        "定义 函数 f() -> 整数\n变量 x = 1\n结束\n",
        "非空函数体自然结束"
    ));

    let nested = lower_source(
        "\
定义 函数 f(任意 x)
    返回 g(x)
结束
定义 函数 g(任意 x) -> 整数
    返回 x
结束
",
    );
    let error = execute(&nested, vec![Object::string("bad")]).unwrap_err();
    assert!(error.contains("函数 g 返回无效"), "{error}");
    assert!(error.contains("第 1 个返回值"), "{error}");

    let recursive = lower_source(
        "\
定义 函数 f(整数 n, 任意 x) -> 整数
    如果 n 等于 0 那么
        返回 x
    结束
    返回 f(n 减 1, x)
结束
",
    );
    let error = execute(&recursive, vec![Object::Int(1), Object::string("bad")]).unwrap_err();
    assert!(error.contains("函数 f 返回无效"), "{error}");
    assert!(error.contains("第 1 个返回值"), "{error}");

    let mut unknown = lower_source("定义 函数 f(任意 x)\n返回 x\n结束\n");
    unknown.functions[0].return_types = vec!["状态".to_string()];
    let error = execute(&unknown, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("返回类型 状态"), "{error}");
    assert!(error.contains("不在受限基本类型检查子集"), "{error}");
    let error = execute(&unknown, vec![]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
    assert!(!error.contains("返回类型"), "{error}");

    let mut wrong_count = lower_source("定义 函数 f() -> 整数\n返回 1\n结束\n");
    let returned = match &mut wrong_count.functions[0].blocks[0].terminator {
        Some(MirTerminator::Return { values, .. }) => values,
        other => panic!("预期 Return，实际 {other:?}"),
    };
    let value = returned[0];
    returned.push(value);
    let error = execute(&wrong_count, vec![]).unwrap_err();
    assert!(error.contains("返回值数量不符"), "{error}");
    assert!(error.contains("声明 1 个，实际 2 个"), "{error}");
}

#[test]
fn 基本多返回值按位置检查并与参考引擎一致() {
    let all_types = "\
定义 函数 f() -> (整数, 小数, 字符串, 布尔, 数组, 字典, 字符, 字节)
    返回 1, 1.5, \"凡\", 真, [1], {\"键\": 2}, '凡', 255
结束
";
    assert_object_parity(all_types, &[]);

    let byte = "定义 函数 f(任意 a, 任意 b) -> (字节, 字节)\n返回 a, b\n结束\n";
    for args in [
        vec![Object::Byte(7), Object::Int(255)],
        vec![Object::Int(0), Object::Byte(0)],
    ] {
        assert_object_parity(byte, &args);
    }

    let destructured = "\
定义 函数 f(任意 x)
    变量 a, b = g(x)
    返回 [a, b]
结束
定义 函数 g(任意 x) -> (整数, 字符串)
    返回 x, \"ok\"
结束
";
    assert_object_parity(destructured, &[Object::Int(7)]);

    let branches = "\
定义 函数 f(整数 n) -> (整数, 字符串)
    如果 n 小于 0 那么
        返回 0 减 1, \"负数\"
    否则
        返回 n, \"非负\"
    结束
    返回 0, \"兜底\"
结束
";
    let module = lower_source(branches);
    for n in [-1, 0, 3] {
        let args = vec![Object::Int(n)];
        let expected = assert_object_parity(branches, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }

    let recursive = "\
定义 函数 f(整数 n, 整数 x) -> (整数, 整数)
    如果 n 等于 0 那么
        返回 x, x 加 1
    结束
    变量 a, b = f(n 减 1, x)
    返回 a, b
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 3] {
        let args = vec![Object::Int(n), Object::Int(9)];
        let expected = assert_object_parity(recursive, &args);
        assert_eq!(execute(&module, args).unwrap(), expected);
    }
}

#[test]
fn 多返回值数量和每个位置错误在写回前明确失败() {
    let source = "\
定义 函数 f(任意 a, 任意 b, 任意 c) -> (整数, 字符串, 布尔)
    返回 a, b, c
结束
";
    let module = lower_source(source);
    for (args, position) in [
        (
            vec![
                Object::string("bad"),
                Object::string("ok"),
                Object::Bool(true),
            ],
            1,
        ),
        (vec![Object::Int(1), Object::Int(2), Object::Bool(true)], 2),
        (
            vec![Object::Int(1), Object::string("ok"), Object::Int(3)],
            3,
        ),
    ] {
        let error = execute(&module, args).unwrap_err();
        assert!(
            error.contains(&format!("第 {position} 个返回值")),
            "{error}"
        );
        assert!(error.contains("类型不匹配"), "{error}");
    }

    let named = execute(
        &module,
        vec![
            Object::named("状态", Object::Int(1)),
            Object::string("ok"),
            Object::Bool(true),
        ],
    )
    .unwrap_err();
    assert!(named.contains("第 1 个返回值"), "{named}");
    assert!(named.contains("Named 包装"), "{named}");

    let byte = lower_source("定义 函数 f() -> (整数, 字节)\n返回 1, 256\n结束\n");
    let error = execute(&byte, vec![]).unwrap_err();
    assert!(error.contains("第 2 个返回值"), "{error}");
    assert!(error.contains("字节超出范围"), "{error}");

    let nested = lower_source(
        "\
定义 函数 f()
    返回 g()
结束
定义 函数 g() -> (整数, 字符串)
    返回 1, 2
结束
",
    );
    let error = execute(&nested, vec![]).unwrap_err();
    assert!(error.contains("函数 g 返回无效"), "{error}");
    assert!(error.contains("第 2 个返回值"), "{error}");

    let mut unknown = lower_source("定义 函数 f(任意 x) -> (整数, 字符串)\n返回 x, \"ok\"\n结束\n");
    unknown.functions[0].return_types[1] = "状态".to_string();
    let error = execute(&unknown, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("第 2 个返回类型 状态"), "{error}");
    let error = execute(&unknown, vec![]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
    assert!(!error.contains("返回类型"), "{error}");

    let mut wrong_count = lower_source("定义 函数 f() -> (整数, 字符串)\n返回 1, \"ok\"\n结束\n");
    match &mut wrong_count.functions[0].blocks[0].terminator {
        Some(MirTerminator::Return { values, .. }) => {
            values.pop();
        }
        other => panic!("预期 Return，实际 {other:?}"),
    }
    let error = execute(&wrong_count, vec![]).unwrap_err();
    assert!(error.contains("返回值数量不符"), "{error}");
    assert!(error.contains("声明 2 个，实际 1 个"), "{error}");
}

#[test]
fn 显式空类型只接受nil并与参考引擎一致() {
    let variadic = "\
定义 函数 f(空 x, 空... xs) -> (空, 数组)
    返回 x, xs
结束
";
    let module = lower_source(variadic);
    for rest in [vec![], vec![Object::Nil, Object::Nil]] {
        let mut args = vec![Object::Nil];
        args.extend(rest);
        let expected = assert_object_parity(variadic, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }

    let empty_return = "定义 函数 f() -> 空\n返回\n结束\n";
    assert_object_parity(empty_return, &[]);

    let recursive = "\
定义 函数 f(整数 n, 空 x) -> 空
    如果 n 等于 0 那么
        返回 x
    结束
    返回 f(n 减 1, x)
结束
";
    for n in [0, 2] {
        assert_object_parity(recursive, &[Object::Int(n), Object::Nil]);
    }
}

#[test]
fn 非nil值不能通过空参数rest或返回检查() {
    let parameter = lower_source("定义 函数 f(空 x)\n返回 x\n结束\n");
    let error = execute(&parameter, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("参数 x"), "{error}");
    assert!(error.contains("声明为 空"), "{error}");

    let rest = lower_source("定义 函数 f(空... xs)\n返回 xs\n结束\n");
    let error = execute(&rest, vec![Object::Nil, Object::Int(1)]).unwrap_err();
    assert!(error.contains("rest 元素 1"), "{error}");
    assert!(error.contains("声明为 空"), "{error}");

    let named = execute(&parameter, vec![Object::named("状态", Object::Nil)]).unwrap_err();
    assert!(named.contains("Named 包装"), "{named}");

    let returned = lower_source("定义 函数 f(任意 x) -> 空\n返回 x\n结束\n");
    let error = execute(&returned, vec![Object::Bool(false)]).unwrap_err();
    assert!(error.contains("第 1 个返回值"), "{error}");
    assert!(error.contains("声明为 空"), "{error}");

    let mixed = lower_source("定义 函数 f(任意 a, 任意 b) -> (整数, 空)\n返回 a, b\n结束\n");
    let error = execute(&mixed, vec![Object::Int(1), Object::string("x")]).unwrap_err();
    assert!(error.contains("第 2 个返回值"), "{error}");
    assert!(error.contains("实际为 字符串"), "{error}");

    let error = execute(&parameter, vec![]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
    assert!(!error.contains("声明为 空"), "{error}");
}

#[test]
fn 错误类型接受nil或error并与参考引擎一致() {
    let parameter = "定义 函数 f(错误 e) -> 布尔\n返回 e 等于 空\n结束\n";
    for (arg, expected) in [(Object::Nil, true), (test_error("业务错误"), false)] {
        assert_eq!(
            assert_object_parity(parameter, &[arg]),
            Object::Bool(expected)
        );
    }

    let variadic = "定义 函数 f(错误 first, 错误... rest) -> 布尔\n返回 first 等于 空 或 rest[0] 不等于 空\n结束\n";
    for args in [
        vec![Object::Nil],
        vec![test_error("首个"), Object::Nil, test_error("rest")],
    ] {
        let expected = args[0] == Object::Nil;
        let module = lower_source(variadic);
        let result = assert_object_parity(variadic, &args);
        assert_eq!(result, Object::Bool(expected));
        assert_eq!(execute(&module, args).unwrap(), result);
    }

    let recursive = "\
定义 函数 f(整数 n, 错误 e) -> 布尔
    如果 n 等于 0 那么
        返回 检查错误(e)
    结束
    返回 f(n 减 1, e)
结束
定义 函数 检查错误(错误 e) -> 布尔
    返回 e 等于 空
结束
";
    for e in [Object::Nil, test_error("递归")] {
        let expected = e == Object::Nil;
        assert_eq!(
            assert_object_parity(recursive, &[Object::Int(2), e]),
            Object::Bool(expected)
        );
    }

    let returns = "\
定义 原生(\"error\") 函数 造错误(任意 消息)
    返回 空
结束
定义 函数 f(任意 x) -> (整数, 错误)
    如果 x 那么
        返回 1, 造错误(\"失败\")
    结束
    返回 0, 空
结束
";
    let module = lower_source(returns);
    for x in [Object::Bool(true), Object::Bool(false)] {
        let expected = assert_object_parity(returns, std::slice::from_ref(&x));
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![x.clone()]).unwrap(), expected);
        }
    }
}

#[test]
fn 非nil或error不能通过错误签名检查() {
    let parameter = lower_source("定义 函数 f(错误 e)\n返回 e\n结束\n");
    let error = execute(&parameter, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("参数 e"), "{error}");
    assert!(error.contains("声明为 错误"), "{error}");
    assert!(error.contains("整数 1"), "{error}");

    let named = execute(&parameter, vec![Object::named("状态", Object::Nil)]).unwrap_err();
    assert!(named.contains("Named 包装"), "{named}");

    let rest = lower_source("定义 函数 f(错误... es)\n返回 es\n结束\n");
    let error = execute(&rest, vec![Object::Nil, Object::Bool(true)]).unwrap_err();
    assert!(error.contains("rest 元素 1"), "{error}");
    assert!(error.contains("声明为 错误"), "{error}");

    let returned = lower_source("定义 函数 f(任意 x) -> 错误\n返回 x\n结束\n");
    let error = execute(&returned, vec![Object::string("不是错误")]).unwrap_err();
    assert!(error.contains("第 1 个返回值"), "{error}");
    assert!(error.contains("声明为 错误"), "{error}");

    let mixed = lower_source("定义 函数 f(任意 a, 任意 b) -> (错误, 整数)\n返回 a, b\n结束\n");
    let error = execute(&mixed, vec![Object::Int(1), Object::Int(2)]).unwrap_err();
    assert!(error.contains("第 1 个返回值"), "{error}");
    assert!(error.contains("声明为 错误"), "{error}");
    let error = execute(&mixed, vec![Object::Nil, Object::string("x")]).unwrap_err();
    assert!(error.contains("第 2 个返回值"), "{error}");
    assert!(error.contains("声明为 整数"), "{error}");

    let direct_call = lower_source(
        "定义 函数 接收(错误 e) -> 错误\n返回 e\n结束\n定义 函数 f() -> 布尔\n返回 接收(1) 等于 空\n结束\n",
    );
    let error = execute_named(&direct_call, Some("f"), vec![]).unwrap_err();
    assert!(error.contains("调用 接收 时参数类型无效"), "{error}");
    assert!(
        error.contains("参数 e") && error.contains("声明为 错误"),
        "{error}"
    );

    let error = execute(&parameter, vec![]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
    assert!(!error.contains("声明为 错误"), "{error}");

    let (program, parse_errors) = fan_parser::parse_program(
        "定义 函数 f() -> 错误\n返回 检查 g()\n结束\n定义 函数 g() -> (整数, 错误)\n返回 1, 空\n结束\n",
    );
    assert!(parse_errors.is_empty());
    let error = fan_hir::lower_program(&program).unwrap_err().to_string();
    assert!(
        error.contains("Expr::Check") && error.contains("暂不支持"),
        "{error}"
    );
}

#[test]
fn 未类型化variadic收集剩余参数并与参考引擎一致() {
    let source = "\
定义 函数 f(任意 n)
    变量 零个 = g(n)
    变量 一个 = g(n, n 加 1)
    变量 多个 = g(n, n 加 1, n 加 2)
    变量 展开 = g(n, ...[n 加 1, n 加 2], ...[])
    返回 [零个, 一个, 多个, 展开]
结束
定义 函数 g(任意 首项, 任意... 其余)
    返回 [首项, 其余]
结束
";
    for n in [0, 3, -2] {
        assert_object_parity(source, &[Object::Int(n)]);
    }

    let entry = lower_source("定义 函数 f(任意 首项，任意... 其余)\n返回 [首项, 其余]\n结束\n");
    for args in [
        vec![Object::Int(1)],
        vec![Object::Int(1), Object::Int(2)],
        vec![Object::Int(1), Object::Int(2), Object::Int(3)],
    ] {
        assert_object_parity(
            "定义 函数 f(任意 首项，任意... 其余)\n返回 [首项, 其余]\n结束\n",
            &args,
        );
        let repeated = execute(&entry, args.clone()).unwrap();
        assert_eq!(execute(&entry, args).unwrap(), repeated);
    }
    let error = execute_named(&entry, Some("f"), vec![]).unwrap_err();
    assert!(error.contains("至少 1"), "{error}");

    let shared = "\
定义 函数 f()
    变量 元素 = [1]
    变量 参数 = [元素]
    变量 结果 = g(...参数)
    元素[0] = 9
    返回 [结果, 参数]
结束
定义 函数 g(任意 首项，任意... 其余)
    返回 [首项, 其余]
结束
";
    assert_object_parity(shared, &[]);

    let control = "\
定义 函数 f(任意 n)
    变量 total = 0
    当 n 大于 0 循环
        total = total 加 g(n, ...[1, 2])
        n--
    结束
    返回 total
结束
定义 函数 g(任意 首项，任意... 其余)
    变量 total = 首项
    遍历 其余 中的 x
        total = total 加 x
    结束
    返回 total
结束
";
    for n in [0, 3] {
        assert_object_parity(control, &[Object::Int(n)]);
    }

    let recursive = "\
定义 函数 f(任意 n, 任意... xs)
    如果 n 小于等于 0 那么
        返回 [n, xs]
    结束
    返回 f(n 减 1, ...xs)
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let args = vec![Object::Int(n), Object::Int(7), Object::Int(8)];
        let expected = assert_object_parity(recursive, &args);
        for _ in 0..2 {
            assert_eq!(execute(&module, args.clone()).unwrap(), expected);
        }
    }
}

#[test]
fn 固定函数调用spread与参考引擎一致() {
    let source = "\
定义 函数 f(任意 n)
    变量 xs = [n, n 加 1]
    变量 ys = [4]
    返回 g(0, ...xs, 3, ...ys)
结束
定义 函数 g(任意 a, 任意 b, 任意 c, 任意 d, 任意 e)
    返回 [a, b, c, d, e]
结束
";
    for n in [0, 3, -2] {
        assert_object_parity(source, &[Object::Int(n)]);
    }

    let empty = "\
定义 函数 f()
    变量 xs = []
    返回 g(0, ...xs, 3)
结束
定义 函数 g(任意 a, 任意 b)
    返回 [a, b]
结束
";
    assert_object_parity(empty, &[]);

    let order = "\
定义 函数 f(任意 n)
    变量 xs = [n]
    返回 g(...xs, ++xs[0], ...xs)
结束
定义 函数 g(任意 a, 任意 b, 任意 c)
    返回 [a, b, c]
结束
";
    for n in [0, 3] {
        assert_object_parity(order, &[Object::Int(n)]);
    }

    let control = "\
定义 函数 f(任意 n)
    变量 total = 0
    当 n 大于 0 循环
        total = total 加 g(n, ...[1])
        n--
    结束
    返回 total
结束
定义 函数 g(任意 a, 任意 b)
    返回 a 加 b
结束
";
    for n in [0, 3] {
        assert_object_parity(control, &[Object::Int(n)]);
    }

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0
    结束
    返回 g(n, ...[f(n 减 1)])
结束
定义 函数 g(任意 a, 任意 b)
    返回 a 加 b
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
        }
    }

    let non_array =
        lower_source("定义 函数 f()\n返回 g(...1)\n结束\n定义 函数 g(任意 x)\n返回 x\n结束\n");
    let error = execute(&non_array, vec![]).unwrap_err();
    assert!(error.contains("数组"), "{error}");

    let arity = lower_source(
        "定义 函数 f()\n返回 g(...[1])\n结束\n定义 函数 g(任意 a, 任意 b)\n返回 a 加 b\n结束\n",
    );
    let error = execute(&arity, vec![]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
}

#[test]
fn 基本类型转换成功失败与参考引擎一致() {
    let source = "\
定义 函数 f(任意 x)
    变量 r1 = x 转为 整数
    变量 r2 = x 转为 小数
    返回 [r1, r2]
结束
";
    for value in [
        Object::Int(3),
        Object::Float(3.9),
        Object::Bool(true),
        Object::Bool(false),
        Object::Nil,
    ] {
        assert_object_parity(source, &[value]);
    }

    let literals = "\
定义 函数 f()
    返回 [
        \" 42 \" 转为 整数,
        \"3.5\" 转为 小数,
        1 转为 布尔,
        0 转为 布尔,
        \"未知布尔\" 转为 布尔,
        \"无法转换\" 转为 整数,
        65 转为 字符,
        \"ab\" 转为 字符,
        -1 转为 字符,
        0xD800 转为 字符,
        255 转为 字节,
        256 转为 字节,
        -1 转为 字节,
        12 转为 字符串,
        [1] 转为 数组,
        1 转为 数组,
        {\"a\": 1} 转为 字典,
        [] 转为 字典
    ]
结束
";
    assert_object_parity(literals, &[]);

    let module =
        lower_source("定义 函数 f(任意 x)\n返回 [x 转为 整数, x 转为 小数, x 转为 字节]\n结束\n");
    let named = Object::named("状态", Object::Int(7));
    assert_eq!(
        execute(&module, vec![named.clone()]).unwrap(),
        Object::array(vec![
            Object::tuple(vec![named, Object::Bool(true)]),
            Object::tuple(vec![Object::Float(7.0), Object::Bool(true)]),
            Object::tuple(vec![Object::Byte(7), Object::Bool(true)]),
        ])
    );
    assert_eq!(
        execute(&module, vec![Object::Char('A')]).unwrap(),
        Object::array(vec![
            Object::tuple(vec![Object::Int(65), Object::Bool(true)]),
            Object::tuple(vec![Object::Float(65.0), Object::Bool(true)]),
            Object::tuple(vec![Object::Byte(65), Object::Bool(true)]),
        ])
    );
}

#[test]
fn 类型转换保持求值顺序并覆盖容器循环递归和重复执行() {
    let order = "\
定义 函数 f(任意 n)
    变量 xs = [n]
    变量 r = mark(xs) 转为 整数
    变量 value、ok = r
    变量 after = xs[0]
    返回 [value, ok, after]
结束
定义 函数 mark(任意 xs)
    xs[0]++
    返回 xs[0]
结束
";
    for n in [0, 3] {
        assert_object_parity(order, &[Object::Int(n)]);
    }

    let container = "\
定义 函数 f(任意 n)
    变量 a = [n]
    变量 r = a 转为 数组
    变量 b、ok = r
    b[0] = 99
    返回 [a[0], b[0], ok]
结束
";
    assert_object_parity(container, &[Object::Int(1)]);

    let control = "\
定义 函数 f(任意 n)
    变量 total = 0
    当 n 大于 0 循环
        变量 r = n 转为 字符串
        变量 text、ok = r
        如果 ok 那么
            total = total 加 n
        结束
        n--
    结束
    返回 total
结束
";
    for n in [0, 1, 4] {
        assert_object_parity(control, &[Object::Int(n)]);
    }

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0
    结束
    变量 r = pair(n) 转为 整数
    变量 value、ok = r
    如果 ok 那么
        返回 value 加 f(n 减 1)
    结束
    返回 -1
结束
定义 函数 pair(任意 n)
    返回 n
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
        }
    }

    for target in ["状态", "空", "未知"] {
        assert!(lower_source_should_fail(
            &format!("定义 函数 f(任意 x)\n返回 x 转为 {target}\n结束\n"),
            "仅支持八种基本类型"
        ));
    }

    let module = lower_source("定义 函数 f(任意 x)\n返回 x 转为 布尔\n结束\n");
    let error = execute(&module, vec![Object::Float(1.5)]).unwrap_err();
    assert!(error.contains("一致转换子集"), "{error}");
    let module = lower_source("定义 函数 f()\n返回 \"界\" 转为 字符\n结束\n");
    let error = execute(&module, vec![]).unwrap_err();
    assert!(error.contains("一致转换子集"), "{error}");
    let module = lower_source("定义 函数 f()\n返回 4294967361 转为 字符\n结束\n");
    let error = execute(&module, vec![]).unwrap_err();
    assert!(error.contains("一致转换子集"), "{error}");
}

#[test]
fn 基本类型判断与参考引擎一致并穿透named() {
    let source = "\
定义 函数 f(任意 x)
    返回 [x 是 整数, x 是 小数, x 是 布尔, x 是 数组, x 是 字典, x 是 字符串]
结束
";
    for value in [
        Object::Int(1),
        Object::Float(1.5),
        Object::Bool(true),
        Object::Nil,
    ] {
        assert_object_parity(source, &[value]);
    }

    let literals = "\
定义 函数 f()
    变量 s = \"文本\"
    变量 c = '界'
    变量 t = pair()
    返回 [s 是 字符串, c 是 字符, [] 是 数组, {} 是 字典, 空 是 整数, t 是 数组]
结束
定义 函数 pair()
    返回 1, 2
结束
";
    assert_object_parity(literals, &[]);

    let module = lower_source("定义 函数 f(任意 x)\n返回 [x 是 整数, x 是 字节]\n结束\n");
    assert_eq!(
        execute(&module, vec![Object::named("状态", Object::Int(7))]).unwrap(),
        Object::array(vec![Object::Bool(true), Object::Bool(false)])
    );
    assert_eq!(
        execute(&module, vec![Object::Byte(7)]).unwrap(),
        Object::array(vec![Object::Bool(false), Object::Bool(true)])
    );
}

#[test]
fn 类型判断保持调用顺序并覆盖循环递归和重复执行() {
    let order = "\
定义 函数 f(任意 n)
    变量 xs = [n]
    变量 a = mark(xs) 是 整数
    变量 b = xs[0] 是 整数
    当 n 大于 0 循环
        如果 n 是 整数 那么
            n--
        结束
    结束
    返回 [a, b, n]
结束
定义 函数 mark(任意 xs)
    xs[0]++
    返回 xs[0]
结束
";
    for n in [0, 3] {
        assert_object_parity(order, &[Object::Int(n)]);
    }

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0
    结束
    变量 ok = pair(n) 是 整数
    如果 ok 那么
        返回 n 加 f(n 减 1)
    结束
    返回 -1
结束
定义 函数 pair(任意 n)
    返回 n
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
        }
    }

    for target in ["状态", "空", "未知"] {
        assert!(lower_source_should_fail(
            &format!("定义 函数 f(任意 x)\n返回 x 是 {target}\n结束\n"),
            "仅支持八种基本类型"
        ));
    }
}

#[test]
fn 插值字符串标量容器与named显示正确() {
    let source = "定义 函数 f(任意 x)\n返回 \"前|${x}|${x}|后\"\n结束\n";
    for value in [
        Object::Int(-12),
        Object::Float(1.25),
        Object::bool_of(true),
        Object::Nil,
    ] {
        assert_object_parity(source, &[value]);
    }

    let literals = "\
定义 函数 f()
    变量 a = [1, \"二\"]
    变量 m = {\"n\": 1}
    变量 t = pair()
    返回 \"${a}|${m}|${t}|${'界'}|${空}\"
结束
定义 函数 pair()
    返回 1, 假
结束
";
    assert_object_parity(literals, &[]);

    let module = lower_source(source);
    let named = Object::named("测试模型", Object::Int(9));
    assert_eq!(
        execute(&module, vec![named]).unwrap(),
        Object::string("前|9|9|后")
    );

    let expressions = "\
定义 函数 f(任意 n)
    变量 a = [n]
    变量 m = {\"n\": n}
    返回 \"空${\"\"}相邻${n 加 2 乘 3}|${a[0]}|${m[\"n\"]}|${pair(n)}\"
结束
定义 函数 pair(任意 n)
    返回 n 加 1
结束
";
    for n in [0, 2, -3] {
        assert_object_parity(expressions, &[Object::Int(n)]);
    }

    assert_object_parity("定义 函数 f()\n返回 \"纯文本\"\n结束\n", &[]);
    let empty = "定义 函数 f()\n返回 \"${\"\"}${\"\"}\"\n结束\n";
    assert_object_parity(empty, &[]);
}

#[test]
fn 插值字符串保持调用顺序并覆盖循环递归和重复执行() {
    let order = "\
定义 函数 f(任意 n)
    变量 xs = [n]
    返回 \"${mark(xs)}|${xs[0]}|${mark(xs)}|${xs[0]}\"
结束
定义 函数 mark(任意 xs)
    返回 xs[0]++
结束
";
    for n in [0, 3] {
        assert_object_parity(order, &[Object::Int(n)]);
    }

    let control = "\
定义 函数 f(任意 n)
    变量 text = \"\"
    当 n 大于 0 循环
        如果 n 等于 2 那么
            text = text 加 \"二\"
        否则
            text = text 加 \"${n}\"
        结束
        n--
    结束
    返回 \"[${text}]\"
结束
";
    for n in [0, 1, 4] {
        assert_object_parity(control, &[Object::Int(n)]);
    }

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 \"底\"
    结束
    返回 \"${n}:${pair(n)}:${f(n 减 1)}\"
结束
定义 函数 pair(任意 n)
    返回 n 乘 2
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
        }
    }
}

#[test]
fn tuple调用和变量解构与参考引擎一致() {
    let source = "\
定义 函数 f(任意 n)
    变量 a、b = pair(n)
    变量 t = pair(n 加 1)
    a、b = t
    变量 xs、m = nested(n)
    xs[0]++
    m[\"n\"] += 5
    a, b = pair(a 加 b)
    返回 [a, b, t, xs, m]
结束
定义 函数 pair(任意 n)
    返回 n, n 加 1
结束
定义 函数 nested(任意 n)
    返回 [n], {\"n\": n}
结束
";
    for n in [0, 1, 4, -2] {
        assert_object_parity(source, &[Object::Int(n)]);
    }

    let control = "\
定义 函数 f(任意 n)
    变量 a = 0
    变量 b = 0
    当 n 大于 0 循环
        a、b = pair(n)
        n--
    结束
    返回 [a, b]
结束
定义 函数 pair(任意 n)
    返回 n, n 加 1
结束
";
    for n in [0, 1, 3] {
        assert_object_parity(control, &[Object::Int(n)]);
    }

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0
    结束
    变量 a、b = pair(n)
    a, b = pair(a 加 b)
    返回 a 加 b 加 f(n 减 1)
结束
定义 函数 pair(任意 n)
    返回 n, n 加 1
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
        }
    }
}

#[test]
fn tuple解构非tuple和精确长度错误明确失败() {
    for assign in [false, true] {
        let statement = if assign {
            "变量 a = 0\n变量 b = 0\na、b = t\n"
        } else {
            "变量 a、b = t\n"
        };
        let source = format!("定义 函数 f(任意 t)\n{statement}返回 a\n结束\n");
        let module = lower_source(&source);
        for value in [
            Object::tuple(vec![Object::Int(1)]),
            Object::tuple(vec![Object::Int(1), Object::Int(2), Object::Int(3)]),
            Object::Int(1),
            Object::named(
                "测试元组",
                Object::tuple(vec![Object::Int(1), Object::Int(2)]),
            ),
        ] {
            let error = execute(&module, vec![value]).unwrap_err();
            assert!(error.contains("Tuple"), "{error}");
        }
        let result = execute(
            &module,
            vec![Object::tuple(vec![Object::Int(7), Object::Int(8)])],
        )
        .unwrap();
        assert_eq!(result, Object::Int(7));
    }
}

#[test]
fn 显式列表和无初值多声明与参考引擎一致() {
    let source = "\
定义 函数 f(任意 n)
    变量 a, b = n, n 加 1
    变量 c、d
    c = a 加 b
    d = [n]
    变量 x、y = [a], {\"n\": b}
    x[0]++
    y[\"n\"] += 2
    返回 [a, b, c, d, x, y]
结束
";
    for n in [0, 1, 4, -3] {
        let result = assert_object_parity(source, &[Object::Int(n)]);
        let Object::Array(parts) = result else {
            unreachable!()
        };
        let parts = parts.elements();
        assert_eq!(parts[0], Object::Int(n));
        assert_eq!(parts[1], Object::Int(n + 1));
        assert_eq!(parts[2], Object::Int(2 * n + 1));
        assert_eq!(
            parts[3],
            Object::Array(fan_object::FanArray::new(vec![Object::Int(n)]))
        );
    }

    let calls = "\
定义 函数 f(任意 n)
    变量 a、b = 配对(n), n 加 2
    返回 [a, b]
结束
定义 函数 配对(任意 n)
    返回 n 乘 10
结束
";
    for n in [1, 3] {
        assert_object_parity(calls, &[Object::Int(n)]);
    }

    let control = "\
定义 函数 f(任意 n)
    变量 合计 = 0
    当 n 大于 0 循环
        变量 a、b = n, n 加 1
        合计 += a 加 b
        n--
    结束
    如果 合计 大于 10 那么
        变量 x、y = 合计, 1
        返回 x 减 y
    否则
        变量 x、y = 0, 0
        返回 x 加 y
    结束
    返回 0
结束
";
    assert_eq!(assert_i64_parity(control, &[3]), 14);
    assert_eq!(assert_i64_parity(control, &[1]), 0);

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0
    结束
    变量 a、b = n, n 加 1
    返回 a 加 b 加 f(n 减 1)
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4, 6] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
        }
    }
}

#[test]
fn 显式列表多赋值在全部右值后写回并与参考引擎一致() {
    let source = "\
定义 函数 f(任意 n)
    变量 a = n
    变量 b = n 加 1
    a, b = b, a
    变量 xs = [a, b]
    变量 m = {\"a\": a}
    a、b = 配对(xs), m[\"a\"]
    xs[0] += a
    b++
    返回 [a, b, xs, m]
结束
定义 函数 配对(任意 xs)
    xs[1] = 99
    返回 xs[0]
结束
";
    for n in [0, 1, 5, -2] {
        assert_object_parity(source, &[Object::Int(n)]);
    }

    let control = "\
定义 函数 f(任意 n)
    变量 a = 0
    变量 b = 0
    当 n 大于 0 循环
        a, b = b, a 加 n
        n--
    结束
    如果 a 大于 3 那么
        a、b = b, a
    结束
    返回 [a, b]
结束
";
    for n in [0, 1, 3, 5] {
        assert_object_parity(control, &[Object::Int(n)]);
    }

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0
    结束
    变量 a = n
    变量 b = n 加 1
    a, b = b, a
    返回 a 加 b 加 f(n 减 1)
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
        }
    }
}

#[test]
fn 多值return按顺序收束为tuple并与参考引擎一致() {
    let source = "定义 函数 f()\n返回 1, \"二\", [3]\n结束\n";
    let result = assert_object_parity(source, &[]);
    let Object::Tuple(values) = result else {
        panic!("多值 Return 应收束为 Tuple：{result:?}");
    };
    assert_eq!(values.len(), 3);
    assert_eq!(values[0], Object::Int(1));
    assert_eq!(values[1], Object::string("二"));
    assert_eq!(
        values[2],
        Object::Array(fan_object::FanArray::new(vec![Object::Int(3)]))
    );

    let propagated = "\
定义 函数 f(任意 n)
    变量 第一次 = 配对(n)
    返回 [第一次, 配对(n 加 1)]
结束
定义 函数 配对(任意 n)
    如果 n 大于 0 那么
        返回 n, n 加 1
    结束
    返回 n, n 减 1
结束
";
    for n in [-2, 0, 1, 4] {
        assert_object_parity(propagated, &[Object::Int(n)]);
    }

    let control_flow = "\
定义 函数 f(任意 n)
    当 n 大于 0 循环
        n--
        如果 n 等于 2 那么
            返回 n, 10
        结束
    结束
    返回 n, 20, 30
结束
";
    assert_object_parity(control_flow, &[Object::Int(5)]);
    assert_object_parity(control_flow, &[Object::Int(1)]);

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0, 1
    结束
    返回 n, f(n 减 1)
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 4] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
        assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
    }
}

#[test]
fn 手工空返回值列表明确失败() {
    let mut module = lower_source("定义 函数 f()\n返回 1\n结束\n");
    let mut found = false;
    for block in &mut module.functions[0].blocks {
        if let Some(MirTerminator::Return { values, .. }) = &mut block.terminator {
            values.clear();
            found = true;
        }
    }
    assert!(found);
    let error = execute(&module, vec![]).unwrap_err();
    assert!(error.contains("Return"), "{error}");
}

#[test]
fn 下标读改写复用一次地址并保持数组字典和嵌套顺序() {
    let source = "\
定义 函数 f()
    变量 a = [10, 20]
    变量 计数 = [0]
    a[取位置(计数, 1)] += 5
    变量 旧值 = a[取位置(计数, 0)]++
    变量 新值 = ++a[取位置(计数, 1)]
    变量 m = [[1, 2], [3, 4]]
    m[0][1] += 10
    m[1][0]++
    变量 d = {\"a\": 1}
    d[\"a\"] += 6
    d[\"b\"] = 2
    d[\"b\"]++
    返回 [a, 计数, 旧值, 新值, m, d]
结束
定义 函数 取位置(任意 计数, 任意 位置)
    计数[0]++
    返回 位置
结束
";
    let result = assert_object_parity(source, &[]);
    let expected = result.clone();
    let Object::Array(parts) = result else {
        unreachable!()
    };
    let parts = parts.elements();
    assert_eq!(parts.len(), 6);
    assert_eq!(
        parts[0],
        Object::Array(fan_object::FanArray::new(vec![
            Object::Int(11),
            Object::Int(26)
        ]))
    );
    assert_eq!(
        parts[1],
        Object::Array(fan_object::FanArray::new(vec![Object::Int(3)]))
    );
    assert_eq!(parts[2], Object::Int(10));
    assert_eq!(parts[3], Object::Int(26));
    assert_eq!(
        parts[4],
        Object::Array(fan_object::FanArray::new(vec![
            Object::Array(fan_object::FanArray::new(vec![
                Object::Int(1),
                Object::Int(12)
            ])),
            Object::Array(fan_object::FanArray::new(vec![
                Object::Int(4),
                Object::Int(4)
            ]))
        ]))
    );
    let Object::Dict(d) = &parts[5] else {
        panic!("d 应为字典：{:?}", parts[5]);
    };
    assert_eq!(d.get(&Object::string("a")), Some(Object::Int(7)));
    assert_eq!(d.get(&Object::string("b")), Some(Object::Int(3)));

    let repeated = lower_source(source);
    for _ in 0..2 {
        assert_eq!(execute(&repeated, vec![]).unwrap(), expected);
    }
}

#[test]
fn 下标读改写先取旧值再执行右值并在最后写回() {
    let source = "\
定义 函数 f(任意 n)
    变量 a = [n]
    a[0] += a[0]++
    变量 b = [n]
    b[0] += 修改(b)
    返回 [a[0], b[0]]
结束
定义 函数 修改(任意 a)
    a[0] = 100
    返回 1
结束
";
    for n in [0, 1, 10, -3] {
        let result = assert_object_parity(source, &[Object::Int(n)]);
        let Object::Array(parts) = result else {
            unreachable!()
        };
        let parts = parts.elements();
        assert_eq!(parts[0], Object::Int(n.wrapping_add(n)));
        assert_eq!(parts[1], Object::Int(n.wrapping_add(1)));
    }

    let source = "\
定义 函数 f(任意 n)
    变量 a = [0]
    当 n 大于 0 循环
        a[0] += n
        a[0]++
        n--
    结束
    如果 a[0] 大于 20 那么
        a[0] -= 1
    否则
        a[0] *= 2
    结束
    返回 a[0]
结束
";
    assert_eq!(assert_i64_parity(source, &[3]), 18);
    assert_eq!(assert_i64_parity(source, &[1]), 4);
    assert_eq!(assert_i64_parity(source, &[0]), 0);

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 0
    结束
    变量 a = [n]
    a[0]++
    返回 a[0] 加 f(n 减 1)
结束
";
    for (n, expected) in [(0, 0), (1, 2), (4, 14), (6, 27)] {
        assert_eq!(assert_i64_parity(recursive, &[n]), expected);
    }
}

#[test]
fn 下标读改写运行时失败明确报错() {
    for (source, expected) in [
        (
            "定义 函数 f()\n变量 a = [1]\na[2]++\n返回 a\n结束\n",
            "越界",
        ),
        (
            "定义 函数 f()\n变量 a = [1]\na[\"x\"] += 1\n返回 a\n结束\n",
            "整数",
        ),
        (
            "定义 函数 f()\n变量 d = {}\nd[[1]] += 1\n返回 d\n结束\n",
            "字典键",
        ),
        (
            "定义 函数 f()\n变量 s = \"凡\"\ns[0]++\n返回 s\n结束\n",
            "字符串",
        ),
    ] {
        let module = lower_source(source);
        let error = execute(&module, vec![]).unwrap_err();
        assert!(error.contains(expected), "应包含 {expected:?}：{error}");
    }
}

#[test]
fn 显式native调用在递归帧和重复执行中与参考引擎一致() {
    let source = "\
定义 原生(\"trunc\") 函数 截断(任意 值)
    返回 空
结束
定义 原生(\"ord\") 函数 编码点(任意 值)
    返回 空
结束
定义 原生(\"char\") 函数 字符(任意 值)
    返回 空
结束
定义 函数 f(任意 n)
    如果 n 小于等于 0 那么
        返回 编码点(字符(截断(65.9)))
    结束
    返回 编码点(字符(截断(65.9))) 加 截断(2.9) 加 f(n 减 1)
结束
";
    for (n, expected) in [(0, 65), (1, 132), (4, 333), (6, 467)] {
        assert_eq!(assert_i64_parity(source, &[n]), expected);
    }

    let module = lower_source(source);
    for _ in 0..2 {
        assert_eq!(
            execute_named(&module, Some("f"), vec![Object::Int(4)]).unwrap(),
            Object::Int(333)
        );
    }
}

#[test]
fn native未注册arity和宿主错误明确失败() {
    let arity = "\
定义 原生(\"trunc\") 函数 截断(任意 值)
    返回 空
结束
定义 函数 f()
    返回 截断()
结束
";
    let module = lower_source(arity);
    let error = execute(&module, vec![]).unwrap_err();
    assert!(
        error.contains("trunc") && error.contains("至少需要 1"),
        "{error}"
    );

    let host_error = arity.replace("截断()", "截断(\"不是数字\")");
    let module = lower_source(&host_error);
    let error = execute(&module, vec![]).unwrap_err();
    assert!(
        error.contains("trunc") && error.contains("不能截断为整数"),
        "{error}"
    );

    let unregistered = "\
定义 原生(\"trunc\") 函数 截断(任意 值)
    返回 空
结束
定义 函数 f()
    返回 截断(1.9)
结束
";
    let mut module = lower_source(unregistered);
    for reference in &mut module.bindings.references {
        if let Resolution::NativeAlias { spec, .. } = &mut reference.resolution {
            *spec = "missing.native".to_string();
        }
    }
    for declaration in &mut module.bindings.declarations {
        if declaration.native_spec.as_deref() == Some("trunc") {
            declaration.native_spec = Some("missing.native".to_string());
        }
    }
    let error = execute(&module, vec![]).unwrap_err();
    assert!(
        error.contains("未注册 native 契约") && error.contains("missing.native"),
        "{error}"
    );
}

#[test]
fn native零结果归一为nil且多结果明确拒绝() {
    let source = "\
定义 原生(\"trunc\") 函数 截断(任意 值)
    返回 空
结束
定义 函数 f()
    返回 截断(1.9)
结束
";
    let module = lower_source(source);

    let runtime = std::rc::Rc::new(std::cell::RefCell::new(fan_object::Runtime::new()));
    runtime
        .borrow_mut()
        .register_native(std::rc::Rc::new(fan_object::Builtin::new(
            "trunc",
            Some(1),
            std::rc::Rc::new(|_runtime, _args| Ok(vec![])),
        )));
    let result = execute_named_with_runtime(&module, None, vec![], runtime).unwrap();
    assert_eq!(result, Object::Nil);

    let runtime = std::rc::Rc::new(std::cell::RefCell::new(fan_object::Runtime::new()));
    runtime
        .borrow_mut()
        .register_native(std::rc::Rc::new(fan_object::Builtin::new(
            "trunc",
            Some(1),
            std::rc::Rc::new(|_runtime, _args| Ok(vec![Object::Int(1), Object::Int(2)])),
        )));
    let error = execute_named_with_runtime(&module, None, vec![], runtime).unwrap_err();
    assert!(
        error.contains("返回 2 个值") && error.contains("多值 native"),
        "{error}"
    );
}

#[test]
fn 数组字面量嵌套下标和别名写入与参考引擎一致() {
    let source = "\
定义 函数 f(任意 i)
    变量 a = [1, 2 加 i, [3, 4]]
    变量 b = a[2]
    b[0] = a[1]
    a[1] = 9
    返回 a
结束
";
    for (i, expected) in [
        (0, vec![1, 9, 2, 4]),
        (3, vec![1, 9, 5, 4]),
        (-1, vec![1, 9, 1, 4]),
    ] {
        let result = assert_object_parity(source, &[Object::Int(i)]);
        let Object::Array(array) = result else {
            panic!("应返回数组：{result:?}");
        };
        let elements = array.elements();
        assert_eq!(elements[0], Object::Int(expected[0]));
        assert_eq!(elements[1], Object::Int(expected[1]));
        let Object::Array(nested) = &elements[2] else {
            panic!("第三项应为嵌套数组：{elements:?}");
        };
        assert_eq!(nested.elements()[0], Object::Int(expected[2]));
        assert_eq!(nested.elements()[1], Object::Int(expected[3]));
    }

    let empty = "定义 函数 f()\n返回 []\n结束\n";
    assert_eq!(
        assert_object_parity(empty, &[]),
        Object::Array(fan_object::FanArray::empty())
    );

    let alias = "\
定义 函数 f(任意 i)
    变量 xs = [1, 2, 3]
    变量 ys = xs
    修改(ys, i, 40 加 i)
    返回 xs[i] 加 ys[i]
结束
定义 函数 修改(任意 a, 任意 i, 任意 v)
    a[i] = v
    返回 a[i]
结束
";
    for (i, expected) in [(0, 80), (1, 82), (2, 84)] {
        assert_eq!(assert_i64_parity(alias, &[i]), expected);
    }
}

#[test]
fn 数组在if_switch循环和重复执行中保持共享状态() {
    let source = "\
定义 函数 f(任意 n)
    变量 a = [0, 0, 0, 0]
    变量 i = 0
    当 i 小于 n 循环
        a[i] = i 乘 i
        如果 i 等于 1 那么
            a[i] = a[i] 加 10
        结束
        判断 n
        为 4 则
            a[3] = 7
        其他
            a[3] = 8
        结束
        i++
    结束
    返回 a
结束
";
    for (n, expected) in [
        (0, vec![0, 0, 0, 0]),
        (2, vec![0, 11, 0, 8]),
        (4, vec![0, 11, 4, 7]),
    ] {
        let result = assert_object_parity(source, &[Object::Int(n)]);
        let Object::Array(array) = result else {
            panic!("应返回数组：{result:?}");
        };
        let values: Vec<_> = array
            .elements()
            .into_iter()
            .map(|value| match value {
                Object::Int(value) => value,
                other => panic!("应为 Int：{other:?}"),
            })
            .collect();
        assert_eq!(values, expected);
    }

    let module = lower_source(source);
    for _ in 0..2 {
        let result = execute(&module, vec![Object::Int(4)]).unwrap();
        assert_eq!(result, assert_object_parity(source, &[Object::Int(4)]));
    }
}

#[test]
fn 数组跨递归帧共享且每帧新建数组互不混淆() {
    let source = "\
定义 函数 f(任意 n)
    变量 a = [0, 0, 0, 0, 0]
    变量 合计 = 递归(n, a)
    返回 合计 加 a[n] 乘 100
结束
定义 函数 递归(任意 n, 任意 a)
    变量 本层 = [n]
    本层[0] = 本层[0] 加 1
    a[n] = n 乘 10
    如果 n 小于等于 0 那么
        返回 本层[0]
    结束
    返回 递归(n 减 1, a) 加 本层[0]
结束
";
    for (n, expected) in [(0, 1), (1, 1003), (3, 3010), (4, 4015)] {
        assert_eq!(assert_i64_parity(source, &[n]), expected);
    }
}

#[test]
fn 数组foreach空数组序号continue和break与参考引擎一致() {
    let source = "\
定义 函数 f(任意 n, 任意 mode)
    变量 xs = [10, 20, 30, 40]
    如果 n 等于 0 那么
        xs = []
    结束
    变量 合计 = 0
    遍历 xs 中的 项 序号
        如果 mode 等于 1 且 序号 等于 1 那么
            继续
        结束
        如果 mode 等于 2 且 序号 等于 2 那么
            跳出
        结束
        判断 序号
        为 3 则
            合计 = 合计 加 100
        其他
            合计 = 合计 加 项 加 序号
        结束
    结束
    返回 合计
结束
";
    for (n, mode, expected) in [(0, 0, 0), (4, 0, 163), (4, 1, 142), (4, 2, 31)] {
        assert_eq!(assert_i64_parity(source, &[n, mode]), expected);
    }

    let module = lower_source(source);
    for _ in 0..2 {
        assert_eq!(
            execute(&module, vec![Object::Int(4), Object::Int(0)]).unwrap(),
            Object::Int(163)
        );
    }
}

#[test]
fn foreach嵌套循环提前return和递归帧与参考引擎一致() {
    let nested = "\
定义 函数 f(任意 n)
    变量 结果 = []
    遍历 [1, 2, 3] 中的 外层 外层序号
        遍历 [10, 20] 中的 内层 内层序号
            如果 外层 等于 2 且 内层序号 等于 0 那么
                继续
            结束
            如果 外层 等于 3 且 内层 等于 20 那么
                跳出
            结束
            结果 = 结果 加 [外层 乘 100 加 外层序号 乘 10 加 内层 加 内层序号]
        结束
        如果 外层序号 大于等于 n 那么
            跳出
        结束
    结束
    返回 结果
结束
";
    for n in [0, 1, 3] {
        let result = assert_object_parity(nested, &[Object::Int(n)]);
        let Object::Array(array) = result else {
            panic!("应返回数组：{result:?}");
        };
        assert!(!array.elements().is_empty());
    }

    let early_return = "\
定义 函数 f(任意 target)
    遍历 [1, 2, 3] 中的 项 序号
        如果 项 等于 target 那么
            返回 [项, 序号]
        结束
    结束
    返回 []
结束
";
    for target in [0, 2, 3] {
        let result = assert_object_parity(early_return, &[Object::Int(target)]);
        let Object::Array(array) = result else {
            panic!("应返回数组：{result:?}");
        };
        assert_eq!(array.len(), if target == 0 { 0 } else { 2 });
    }

    let recursive = "\
定义 函数 f(任意 n)
    变量 xs = [0, 0, 0]
    变量 合计 = 递归(n, xs)
    返回 合计 加 xs[n] 乘 100
结束
定义 函数 递归(任意 n, 任意 xs)
    变量 小计 = 0
    遍历 xs 中的 项 序号
        xs[序号] = n 乘 10 加 序号
        小计 = 小计 加 xs[序号]
    结束
    如果 n 等于 0 那么
        返回 小计
    结束
    返回 小计 加 递归(n 减 1, xs)
结束
";
    for (n, expected) in [(0, 3), (1, 136), (2, 299)] {
        assert_eq!(assert_i64_parity(recursive, &[n]), expected);
    }
}

#[test]
fn foreach共享数组元素替换和非数组目标明确失败() {
    let source = "\
定义 函数 f()
    变量 xs = [1, 2, 3]
    变量 ys = xs
    遍历 xs 中的 项 序号
        ys[序号] = 项 乘 10
    结束
    返回 xs
结束
";
    let result = assert_object_parity(source, &[]);
    let Object::Array(array) = result else {
        panic!("应返回数组：{result:?}");
    };
    assert_eq!(
        array.elements(),
        vec![Object::Int(10), Object::Int(20), Object::Int(30)]
    );

    let generic = "\
定义 函数 f(任意 xs)
    遍历 xs 中的 项 序号
        返回 项
    结束
    返回 空
结束
";
    let module = lower_source(generic);
    for target in [Object::Nil, Object::Int(1)] {
        let error = execute(&module, vec![target]).unwrap_err();
        assert!(error.contains("ArrayLen/ForEach"), "{error}");
    }
}

#[test]
fn 字符串foreach返回单字符str和序号并与参考引擎一致() {
    let source = "\
定义 函数 f(任意 mode)
    变量 text = \"A凡😀\"
    如果 mode 等于 3 那么
        text = \"\"
    结束
    变量 singles = \"\"
    遍历 text 中的 ch
        如果 mode 等于 1 且 ch 等于 \"凡\" 那么
            继续
        结束
        singles = singles 加 ch
    结束
    变量 pairs = []
    遍历 text 中的 ch i
        如果 mode 等于 2 且 i 等于 2 那么
            跳出
        结束
        pairs = pairs 加 [[ch, i]]
    结束
    返回 [singles, pairs]
结束
";
    for mode in [0, 1, 2, 3] {
        let result = assert_object_parity(source, &[Object::Int(mode)]);
        let Object::Array(parts) = result else {
            panic!("应返回两元素数组：{result:?}");
        };
        let parts = parts.elements();
        let expected_text = match mode {
            0 | 2 => "A凡😀",
            1 => "A😀",
            _ => "",
        };
        assert_eq!(parts[0], Object::string(expected_text));
        let Object::Array(pairs) = &parts[1] else {
            panic!("pairs 应为数组：{parts:?}");
        };
        let pairs = pairs.elements();
        let expected_len = match mode {
            0 | 1 => 3,
            2 => 2,
            _ => 0,
        };
        assert_eq!(pairs.len(), expected_len);
        for (i, pair) in pairs.into_iter().enumerate() {
            let Object::Array(pair) = pair else {
                panic!("每项应为 [ch,i]：{pair:?}");
            };
            let pair = pair.elements();
            assert!(
                matches!(&pair[0], Object::Str(_)),
                "首变量必须是 Str：{pair:?}"
            );
            assert_eq!(pair[1], Object::Int(i as i64));
        }
    }

    let module = lower_source(source);
    for _ in 0..2 {
        let result = execute(&module, vec![Object::Int(0)]).unwrap();
        assert_eq!(result, assert_object_parity(source, &[Object::Int(0)]));
    }

    let nested = "\
定义 函数 f()
    变量 total = 0
    遍历 [\"a\", \"b\"] 中的 s i
        遍历 \"xy\" 中的 ch j
            遍历 {i: i 加 10} 中的 k v
                total = total 加 i 加 j 加 k 加 v
            结束
        结束
    结束
    返回 total
结束
";
    assert_eq!(assert_i64_parity(nested, &[]), 48);
}

#[test]
fn 字典foreach保持插入顺序并区分单值和键值绑定() {
    let source = "\
定义 函数 f(任意 mode)
    变量 d = {\"a\": 1, 2: 20, 真: 30, \"a\": 4}
    变量 values = []
    遍历 d 中的 value
        values = values 加 [value]
    结束
    变量 pairs = []
    遍历 d 中的 key value
        如果 mode 等于 1 且 value 等于 20 那么
            继续
        结束
        如果 mode 等于 2 且 value 等于 30 那么
            跳出
        结束
        如果 mode 等于 3 且 value 等于 20 那么
            返回 [key, value]
        结束
        d[key] = value 加 1
        pairs = pairs 加 [[key, d[key]]]
    结束
    返回 [values, pairs, d]
结束
";
    for mode in [0, 1, 2] {
        let result = assert_object_parity(source, &[Object::Int(mode)]);
        let Object::Array(parts) = result else {
            panic!("应返回三元素数组：{result:?}");
        };
        let parts = parts.elements();
        let Object::Array(values) = &parts[0] else {
            panic!("values 应为数组：{parts:?}");
        };
        assert_eq!(
            values.elements(),
            vec![Object::Int(4), Object::Int(20), Object::Int(30)]
        );
        let Object::Array(pairs) = &parts[1] else {
            panic!("pairs 应为数组：{parts:?}");
        };
        let pairs = pairs.elements();
        let expected_keys: Vec<Object> = match mode {
            0 => vec![Object::string("a"), Object::Int(2), Object::Bool(true)],
            1 => vec![Object::string("a"), Object::Bool(true)],
            _ => vec![Object::string("a"), Object::Int(2)],
        };
        assert_eq!(pairs.len(), expected_keys.len());
        for (pair, key) in pairs.into_iter().zip(expected_keys) {
            let Object::Array(pair) = pair else {
                panic!("每项应为 [key,value]：{pair:?}");
            };
            let pair = pair.elements();
            assert_eq!(pair[0], key);
        }
        let Object::Dict(dict) = &parts[2] else {
            panic!("d 应为字典：{parts:?}");
        };
        assert_eq!(dict.get(&Object::string("a")), Some(Object::Int(5)));
        assert_eq!(
            dict.get(&Object::Int(2)),
            Some(Object::Int(if mode == 1 { 20 } else { 21 }))
        );
        assert_eq!(
            dict.get(&Object::Bool(true)),
            Some(Object::Int(if mode == 0 || mode == 1 { 31 } else { 30 }))
        );
    }
    assert_eq!(
        assert_object_parity(source, &[Object::Int(3)]),
        Object::Array(fan_object::FanArray::new(vec![
            Object::Int(2),
            Object::Int(20)
        ]))
    );

    let recursive = "\
定义 函数 f(任意 n)
    变量 d = {\"a\": 1, \"b\": 2}
    返回 递归(n, d)
结束
定义 函数 递归(任意 n, 任意 d)
    变量 total = 0
    遍历 d 中的 key value
        d[key] = value 加 n
        total = total 加 d[key]
    结束
    如果 n 等于 0 那么
        返回 total
    结束
    返回 total 加 递归(n 减 1, d)
结束
";
    for (n, expected) in [(0, 3), (1, 10), (2, 25)] {
        assert_eq!(assert_i64_parity(recursive, &[n]), expected);
    }

    let empty = "\
定义 函数 f()
    变量 total = 0
    遍历 {} 中的 key value
        total = 1
    结束
    返回 total
结束
";
    assert_eq!(assert_i64_parity(empty, &[]), 0);
}

#[test]
fn 数组和字典spread保持求值时点顺序与浅合并语义() {
    let source = "\
定义 函数 f()
    变量 xs = [1, 2]
    变量 a = [0, ...xs, 修改数组(xs), xs[0], ...[], ...[3]]
    变量 d = {\"a\": 1, \"b\": 2}
    变量 m = {\"zero\": 0, ...d, \"after\": 修改字典(d), \"last\": d[\"a\"], ...{\"b\": 20, \"c\": 3}}
    返回 [a, m, d]
结束
定义 函数 修改数组(任意 xs)
    xs[0] = 9
    返回 0
结束
定义 函数 修改字典(任意 d)
    d[\"a\"] = 9
    d[\"c\"] = 4
    返回 0
结束
";
    let result = assert_object_parity(source, &[]);
    let Object::Array(parts) = result else {
        panic!("应返回 [a,m,d]：{result:?}");
    };
    let parts = parts.elements();
    assert_eq!(
        parts[0],
        Object::Array(fan_object::FanArray::new(vec![
            Object::Int(0),
            Object::Int(1),
            Object::Int(2),
            Object::Int(0),
            Object::Int(9),
            Object::Int(3),
        ]))
    );

    let Object::Dict(m) = &parts[1] else {
        panic!("m 应为字典：{parts:?}");
    };
    assert_eq!(
        m.keys(),
        vec![
            Object::string("zero"),
            Object::string("a"),
            Object::string("b"),
            Object::string("after"),
            Object::string("last"),
            Object::string("c"),
        ]
    );
    for (key, expected) in [
        ("zero", 0),
        ("a", 1),
        ("b", 20),
        ("after", 0),
        ("last", 9),
        ("c", 3),
    ] {
        assert_eq!(m.get(&Object::string(key)), Some(Object::Int(expected)));
    }
    let Object::Dict(d) = &parts[2] else {
        panic!("d 应为字典：{parts:?}");
    };
    assert_eq!(d.get(&Object::string("a")), Some(Object::Int(9)));
    assert_eq!(d.get(&Object::string("b")), Some(Object::Int(2)));
    assert_eq!(d.get(&Object::string("c")), Some(Object::Int(4)));

    let alias = "\
定义 函数 f()
    变量 xs = [1, 2]
    变量 a = [...xs]
    a[0] = 7
    变量 d = {\"a\": 1}
    变量 m = {...d}
    m[\"a\"] = 8
    返回 [xs, a, d, m]
结束
";
    let Object::Array(parts) = assert_object_parity(alias, &[]) else {
        unreachable!()
    };
    let parts = parts.elements();
    assert_eq!(
        parts[0],
        Object::Array(fan_object::FanArray::new(vec![
            Object::Int(1),
            Object::Int(2)
        ]))
    );
    assert_eq!(
        parts[1],
        Object::Array(fan_object::FanArray::new(vec![
            Object::Int(7),
            Object::Int(2)
        ]))
    );
    for (dict, expected) in [(&parts[2], 1), (&parts[3], 8)] {
        let Object::Dict(dict) = dict else {
            panic!("应为字典：{dict:?}");
        };
        assert_eq!(dict.get(&Object::string("a")), Some(Object::Int(expected)));
    }

    let recursive = "\
定义 函数 f(任意 n)
    如果 n 等于 0 那么
        返回 [...[n]]
    结束
    返回 [...[n], ...f(n 减 1)]
结束
";
    let module = lower_source(recursive);
    for n in [0, 1, 3] {
        let expected = assert_object_parity(recursive, &[Object::Int(n)]);
        assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), expected);
    }
}

#[test]
fn spread非容器目标明确失败且不返回空容器() {
    let array = lower_source("定义 函数 f(任意 x)\n返回 [...x]\n结束\n");
    let error = execute(&array, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("ArrayConcat"), "{error}");

    let dict = lower_source("定义 函数 f(任意 x)\n返回 {...x}\n结束\n");
    let error = execute(&dict, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("DictMerge"), "{error}");
}

#[test]
fn foreach非支持目标明确失败且普通字符串下标仍返回字符() {
    let source = "\
定义 函数 f(任意 target, 任意 位置)
    遍历 target 中的 value
        返回 value
    结束
    返回 空
结束
";
    let module = lower_source(source);
    for target in [Object::Nil, Object::Int(1), Object::Bool(true)] {
        let error = execute(&module, vec![target, Object::Int(0)]).unwrap_err();
        assert!(error.contains("ArrayLen/ForEach"), "{error}");
    }

    let mut invalid = module;
    let position = invalid.functions[0].params[1].value;
    let mut changed = 0;
    for block in &mut invalid.functions[0].blocks {
        for instruction in &mut block.instructions {
            if let MirInstructionKind::IterGet { index, .. } = &mut instruction.kind {
                *index = position;
                changed += 1;
            }
        }
    }
    assert_eq!(changed, 1);
    let array = || Object::Array(fan_object::FanArray::new(vec![Object::Int(10)]));
    for (index, fragment) in [
        (Object::Int(-1), "位置越界"),
        (Object::Int(1), "位置越界"),
        (Object::string("0"), "位置必须是整数"),
    ] {
        let error = execute(&invalid, vec![array(), index]).unwrap_err();
        assert!(error.contains(fragment), "{error}");
    }

    let char_index = "定义 函数 f()\n返回 \"凡\"[0]\n结束\n";
    assert_eq!(assert_object_parity(char_index, &[]), Object::Char('凡'));
}

#[test]
fn 数组越界非整数下标和非数组目标明确失败() {
    let get = "\
定义 函数 f(任意 a, 任意 i)
    返回 a[i]
结束
";
    let module = lower_source(get);
    let array = || {
        Object::Array(fan_object::FanArray::new(vec![
            Object::Int(10),
            Object::Int(20),
        ]))
    };
    for index in [-1i64, 2, 100] {
        let error = execute(&module, vec![array(), Object::Int(index)]).unwrap_err();
        assert!(error.contains("数组下标越界"), "{error}");
    }
    let error = execute(&module, vec![array(), Object::string("0")]).unwrap_err();
    assert!(error.contains("下标必须是整数"), "{error}");
    let error = execute(&module, vec![Object::Int(1), Object::Int(0)]).unwrap_err();
    assert!(error.contains("不支持该下标读取"), "{error}");

    let set = "\
定义 函数 f(任意 a, 任意 i)
    a[i] = 9
    返回 a
结束
";
    let module = lower_source(set);
    let error = execute(&module, vec![array(), Object::Int(2)]).unwrap_err();
    assert!(error.contains("数组下标越界"), "{error}");
    let Object::Array(after) = execute(&module, vec![array(), Object::Int(1)]).unwrap() else {
        unreachable!()
    };
    assert_eq!(after.elements()[1], Object::Int(9));
}

#[test]
fn 字典字面量重复键缺失键和嵌套结果与参考引擎一致() {
    let source = "\
定义 函数 f(任意 k)
    变量 d = {\"a\": 1, 2: \"二\", 真: 3, \"a\": 4, k: [5]}
    变量 缺失 = d[\"不存在\"]
    d[\"缺失\"] = 缺失
    d[2] = 7
    d[k] = {\"嵌套\": k}
    返回 d
结束
";
    for k in [4, 5] {
        let result = assert_object_parity(source, &[Object::Int(k)]);
        let Object::Dict(dict) = result else {
            panic!("应返回字典：{result:?}");
        };
        assert_eq!(dict.get(&Object::string("a")), Some(Object::Int(4)));
        assert_eq!(dict.get(&Object::Int(2)), Some(Object::Int(7)));
        assert_eq!(dict.get(&Object::Bool(true)), Some(Object::Int(3)));
        assert_eq!(dict.get(&Object::string("不存在")), None);
        assert_eq!(dict.get(&Object::string("缺失")), Some(Object::Nil));
        assert!(matches!(dict.get(&Object::Int(k)), Some(Object::Dict(_))));
    }

    let empty = "定义 函数 f()\n返回 {}\n结束\n";
    let Object::Dict(dict) = assert_object_parity(empty, &[]) else {
        panic!("空字面量应返回字典");
    };
    assert!(dict.is_empty());

    let missing = "\
定义 函数 f()
    变量 d = {}
    返回 d[\"无此键\"]
结束
";
    assert_eq!(assert_object_parity(missing, &[]), Object::Nil);

    let nested = "\
定义 函数 f()
    变量 d = {\"数组\": [1, 2], \"字典\": {\"内层\": 3}}
    d[\"数组\"][0] = 10
    d[\"字典\"][\"内层\"] = 20
    返回 d
结束
";
    let Object::Dict(dict) = assert_object_parity(nested, &[]) else {
        panic!("应返回嵌套字典");
    };
    let Some(Object::Array(array)) = dict.get(&Object::string("数组")) else {
        panic!("数组键应存在");
    };
    assert_eq!(array.get(0), Some(Object::Int(10)));
    let Some(Object::Dict(inner)) = dict.get(&Object::string("字典")) else {
        panic!("字典键应存在");
    };
    assert_eq!(inner.get(&Object::string("内层")), Some(Object::Int(20)));
}

#[test]
fn 字典别名函数参数循环和重复执行共享写入() {
    let alias = "\
定义 函数 f(任意 n)
    变量 d = {0: 0, 1: 1}
    变量 e = d
    修改(e, n, 40 加 n)
    返回 d[n] 加 e[n]
结束
定义 函数 修改(任意 d, 任意 k, 任意 v)
    d[k] = v
    返回 d[k]
结束
";
    for n in [0, 1] {
        assert_eq!(assert_i64_parity(alias, &[n]), 80 + n * 2);
    }

    let loop_source = "\
定义 函数 f(任意 n)
    变量 d = {}
    变量 i = 0
    当 i 小于 n 循环
        d[i] = i 乘 i
        如果 i 等于 1 那么
            d[\"one\"] = d[i] 加 10
        结束
        i++
    结束
    返回 d
结束
";
    let module = lower_source(loop_source);
    for n in [0, 2, 4] {
        let result = assert_object_parity(loop_source, &[Object::Int(n)]);
        let Object::Dict(dict) = &result else {
            panic!("应返回字典：{result:?}");
        };
        for i in 0..n {
            assert_eq!(dict.get(&Object::Int(i)), Some(Object::Int(i * i)));
        }
        if n > 1 {
            assert_eq!(dict.get(&Object::string("one")), Some(Object::Int(11)));
        }
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), result);
        }
    }
}

#[test]
fn 字典跨递归帧共享且每帧新字面量互不混淆() {
    let source = "\
定义 函数 f(任意 n)
    变量 d = {}
    变量 合计 = 递归(n, d)
    返回 合计 加 d[n] 乘 100
结束
定义 函数 递归(任意 n, 任意 d)
    变量 本层 = {\"n\": n}
    本层[\"n\"] = 本层[\"n\"] 加 1
    d[n] = n 乘 10
    如果 n 小于等于 0 那么
        返回 本层[\"n\"]
    结束
    返回 递归(n 减 1, d) 加 本层[\"n\"]
结束
";
    for n in [0, 1, 3, 4] {
        assert_i64_parity(source, &[n]);
    }
}

#[test]
fn 字典非法键和未支持target明确失败() {
    let literal = "\
定义 函数 f()
    返回 {[1]: 2}
结束
";
    let module = lower_source(literal);
    let error = execute(&module, vec![]).unwrap_err();
    assert!(error.contains("不支持的字典键类型"), "{error}");

    let get = "\
定义 函数 f()
    变量 d = {}
    变量 k = [1]
    返回 d[k]
结束
";
    let error = execute(&lower_source(get), vec![]).unwrap_err();
    assert!(error.contains("不支持的字典键类型"), "{error}");

    let set = "\
定义 函数 f()
    变量 d = {}
    变量 k = {\"bad\": 1}
    d[k] = 2
    返回 d
结束
";
    let error = execute(&lower_source(set), vec![]).unwrap_err();
    assert!(error.contains("不支持的字典键类型"), "{error}");
}

#[test]
fn 字符串按unicode字符读取并与参考引擎一致() {
    let direct = "\
定义 函数 f(任意 i)
    变量 s = \"A凡😀语言\"
    返回 字符(s, i 加 1)
结束
定义 函数 字符(任意 s, 任意 i)
    返回 s[i]
结束
";
    for (i, expected) in [(-1, 'A'), (0, '凡'), (1, '😀'), (2, '语'), (3, '言')] {
        assert_eq!(
            assert_object_parity(direct, &[Object::Int(i)]),
            Object::Char(expected)
        );
    }

    let loop_source = "\
定义 函数 f(任意 n)
    变量 s = \"A凡😀语言\"
    变量 chars = []
    变量 i = 0
    当 i 小于 n 循环
        chars = chars 加 [s[i]]
        i++
    结束
    返回 chars
结束
";
    for n in [0, 2, 5] {
        let result = assert_object_parity(loop_source, &[Object::Int(n)]);
        let Object::Array(array) = &result else {
            panic!("应返回字符数组：{result:?}");
        };
        assert_eq!(array.len(), n as usize);
        let module = lower_source(loop_source);
        for _ in 0..2 {
            assert_eq!(execute(&module, vec![Object::Int(n)]).unwrap(), result);
        }
    }
}

#[test]
fn 字符串空串越界非整数和写入明确失败() {
    let get = "\
定义 函数 f(任意 s, 任意 i)
    返回 s[i]
结束
";
    let module = lower_source(get);
    for (s, i) in [("", 0), ("凡", -1), ("凡", 1), ("😀", 1)] {
        let error = execute(&module, vec![Object::string(s), Object::Int(i)]).unwrap_err();
        assert!(error.contains("字符串下标越界"), "{error}");
    }
    let error = execute(&module, vec![Object::string("abc"), Object::string("0")]).unwrap_err();
    assert!(error.contains("字符串下标必须是整数"), "{error}");

    let set = "\
定义 函数 f()
    变量 s = \"abc\"
    s[0] = \"x\"
    返回 s
结束
";
    let error = execute(&lower_source(set), vec![]).unwrap_err();
    assert!(error.contains("字符串仅可读取"), "{error}");
}

#[test]
fn 非布尔branch和参数数量错误不panic() {
    let module = lower_source("定义 函数 f(任意 x)\n如果 x 那么\n返回 1\n结束\n返回 0\n结束\n");
    let error = execute(&module, vec![Object::Int(1)]).unwrap_err();
    assert!(error.contains("必须是 Bool"), "{error}");
    let error = execute(&module, vec![]).unwrap_err();
    assert!(error.contains("参数数量不符"), "{error}");
}
