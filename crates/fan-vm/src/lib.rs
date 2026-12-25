//! 凡语言栈式字节码虚拟机。
//!
//! 输入是 fan-code 编译产出的 [`ModuleChunk`]，本 crate 不依赖 parser/AST，只做
//! 取指-译码-执行。运行时值复用 fan-object 的 `Object`，原生内建与 FFI 通过
//! `Runtime` 的原生表接入，VM 不重复实现宿主能力。
//!
//! ```text
//! fan-code（编译）→ ModuleChunk → fan-vm（本 crate，执行）
//! ```

mod bridge;
mod error;
mod frame;
mod loader;
mod ops;
mod scheduler;
mod upvalue;
mod value;
mod vm;
mod vm_function;

pub use error::{VmError, VmResult};
pub use loader::ModuleLoader;
pub use upvalue::ModuleId;
pub use vm::{
    MethodTables, MethodTarget, SharedMethodTables, SharedMixfixRegistry, SharedModules, Vm,
    MAIN_MODULE,
};
pub use vm_function::{SharedRegistry, VmFunctionRegistry};

#[cfg(test)]
mod tests {
    use super::*;
    use fan_code::compiler::compile_program;
    use fan_code::{compile_program_for_vm, VmCodegen};
    use fan_object::{Object, Runtime};
    use fan_parser::parse_program;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn run_source(source: &str) -> Result<Object, VmError> {
        run_source_with_codegen(source, VmCodegen::Ast)
    }

    fn run_source_with_codegen(source: &str, codegen: VmCodegen) -> Result<Object, VmError> {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "测试源码不应有解析错误：{errors:?}");
        let module = compile_program_for_vm(&program, codegen).expect("编译应成功");
        let runtime = Rc::new(RefCell::new(Runtime::new()));
        let mut vm = Vm::new(&module, runtime);
        vm.run()
    }

    fn assert_run_both(source: &str, expected: Object) {
        for codegen in [VmCodegen::Ast, VmCodegen::Hir] {
            let result = run_source_with_codegen(source, codegen);
            assert_eq!(
                result.unwrap_or_else(|error| panic!("{codegen:?} 执行失败：{error}")),
                expected,
                "源码：{source}"
            );
        }
    }

    fn assert_error_both(source: &str, needle: &str) {
        for codegen in [VmCodegen::Ast, VmCodegen::Hir] {
            let error =
                run_source_with_codegen(source, codegen).expect_err("非法读改写应在运行期失败");
            let message = error.to_string();
            assert!(
                message.contains(needle),
                "{codegen:?} 错误应包含 {needle:?}，实际：{message}"
            );
        }
    }

    fn run_with_natives(source: &str) -> Result<Object, VmError> {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "测试源码不应有解析错误：{errors:?}");
        let module = compile_program(&program).expect("编译应成功");
        let runtime = Rc::new(RefCell::new(Runtime::new()));
        fan_native::register_natives(&mut runtime.borrow_mut());
        let mut vm = Vm::new(&module, runtime);
        vm.run()
    }

    #[test]
    fn 字面量与算术运算() {
        assert_eq!(run_source("1 加 2 乘 3").unwrap(), Object::Int(7));
    }

    #[test]
    fn 变量声明赋值与读取() {
        let src = "变量 甲 = 10\n甲 = 甲 加 5\n甲";
        assert_eq!(run_source(src).unwrap(), Object::Int(15));
    }

    #[test]
    fn 条件语句选择分支() {
        let src =
            "变量 甲 = 3\n变量 乙 = 0\n如果 甲 大于 2 那么\n  乙 = 100\n否则\n  乙 = 1\n结束\n乙";
        assert_eq!(run_source(src).unwrap(), Object::Int(100));
    }

    #[test]
    fn while循环累加() {
        let src = "变量 和 = 0\n变量 序号 = 1\n当 序号 小于等于 5 循环\n  和 = 和 加 序号\n  序号 = 序号 加 1\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(15));
    }

    #[test]
    fn 自定义函数调用与返回() {
        let src = "函数 加倍(整数 n) -> 整数\n  返回 n 乘 2\n结束\n加倍(21)";
        assert_eq!(run_source(src).unwrap(), Object::Int(42));
    }

    #[test]
    fn 函数多语句修改局部变量() {
        let src =
            "函数 计算(整数 n) -> 整数\n  变量 甲 = n\n  甲 = 甲 加 1\n  返回 甲\n结束\n计算(41)";
        assert_eq!(run_source(src).unwrap(), Object::Int(42));
    }

    #[test]
    fn 短路逻辑不求值失效分支() {
        // 触发() 被调用即除零报错；短路时该函数不应被调用。
        let prelude = "函数 触发() -> 整数\n  变量 甲 = 1\n  变量 乙 = 0\n  返回 甲 / 乙\n结束\n";
        let src_false = format!("{prelude}假 且 触发()");
        assert_eq!(run_source(&src_false).unwrap(), Object::Bool(false));
        let src_true = format!("{prelude}真 或 触发()");
        assert_eq!(run_source(&src_true).unwrap(), Object::Bool(true));
        // 非短路时右侧确实被求值（除零报错）。
        let src_eval = format!("{prelude}真 且 触发()");
        assert!(run_source(&src_eval).is_err());
    }

    #[test]
    fn repeat后判断循环至少执行一次() {
        let src = "变量 甲 = 0\n重复\n  甲 = 甲 加 1\n直到 甲 大于等于 3 结束\n甲";
        assert_eq!(run_source(src).unwrap(), Object::Int(3));
    }

    #[test]
    fn times计数循环执行固定次数() {
        let src = "变量 和 = 0\n重复 5 次\n  和 = 和 加 2\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(10));
    }

    #[test]
    fn 函数多返回值解构() {
        let src =
            "函数 交换(整数 a, 整数 b)\n  返回 b、a\n结束\n变量 甲、乙 = 交换(1, 2)\n甲 加 乙";
        assert_eq!(run_source(src).unwrap(), Object::Int(3));
    }

    #[test]
    fn 多目标赋值解构元组() {
        let src = "变量 甲 = 0\n变量 乙 = 0\n甲、乙 = 7、8\n甲 乘 10 加 乙";
        assert_eq!(run_source(src).unwrap(), Object::Int(78));
    }

    #[test]
    fn 默认参数缺省时取默认值() {
        let src = "函数 加法(整数 a, 整数 b = 10)\n  返回 a 加 b\n结束\n加法(5)";
        assert_eq!(run_source(src).unwrap(), Object::Int(15));
    }

    #[test]
    fn 默认参数显式传参覆盖默认值() {
        let src = "函数 加法(整数 a, 整数 b = 10)\n  返回 a 加 b\n结束\n加法(5, 6)";
        assert_eq!(run_source(src).unwrap(), Object::Int(11));
    }

    #[test]
    fn 多个默认参数逐个缺省() {
        let src =
            "函数 合计(整数 a, 整数 b = 100, 整数 c = 1000)\n  返回 a 加 b 加 c\n结束\n合计(1, 2)";
        assert_eq!(run_source(src).unwrap(), Object::Int(1003));
    }

    #[test]
    fn 可变参数收束为数组() {
        let src = "函数 收集(任意 头, 任意... 尾)\n  返回 尾\n结束\n收集(0, 1, 2, 3)";
        match run_source(src).unwrap() {
            Object::Array(items) => {
                assert_eq!(
                    *items.0.borrow(),
                    vec![Object::Int(1), Object::Int(2), Object::Int(3)]
                );
            }
            other => panic!("应为数组，实际为 {other:?}"),
        }
    }

    #[test]
    fn 可变参数无多余实参时为空数组() {
        let src = "函数 收集(任意 头, 任意... 尾)\n  返回 尾\n结束\n收集(9)";
        assert!(matches!(run_source(src).unwrap(), Object::Array(a) if a.0.borrow().is_empty()));
    }

    #[test]
    fn 参数个数不足且无默认值时报错() {
        let src = "函数 甲(任意 a, 任意 b)\n  返回 a\n结束\n甲(1)";
        assert!(run_source(src).is_err());
    }

    #[test]
    fn 非可变函数实参过多时报错() {
        let src = "函数 甲(任意 a)\n  返回 a\n结束\n甲(1, 2)";
        assert!(run_source(src).is_err());
    }

    #[test]
    fn 原生len求字符串与数组长度() {
        assert_eq!(run_with_natives("len(\"你好凡\")").unwrap(), Object::Int(3));
        let src = "函数 包装(任意... 尾)\n  返回 len(尾)\n结束\n包装(1, 2, 3, 4)";
        assert_eq!(run_with_natives(src).unwrap(), Object::Int(4));
    }

    #[test]
    fn 定义原生别名映射到原生调用() {
        // `定义 原生` 不生成字节码函数体，凡语名经别名表直接转 CallNative。
        let src = "定义 原生(\"len\") 函数 长度(任意 值)\n 返回 空\n结束\n长度(\"abcd\")";
        assert_eq!(run_with_natives(src).unwrap(), Object::Int(4));
        let src2 = "定义 原生(\"type\") 函数 类型名(任意 值) -> 字符串\n 返回 空\n结束\n类型名(7)";
        assert_eq!(run_with_natives(src2).unwrap(), Object::string("integer"));
    }

    #[test]
    fn 原生type返回运行时类型名() {
        assert_eq!(
            run_with_natives("type(42)").unwrap(),
            Object::string("integer")
        );
        assert_eq!(
            run_with_natives("type(\"x\")").unwrap(),
            Object::string("string")
        );
    }

    #[test]
    fn 原生函数参与凡语函数组合() {
        let src = "函数 双倍长度(任意 文本)\n  返回 len(文本) 乘 2\n结束\n双倍长度(\"abcd\")";
        assert_eq!(run_with_natives(src).unwrap(), Object::Int(8));
    }

    #[test]
    fn 数组字面量与下标读取() {
        let src = "变量 组 = [10, 20, 30]\n组[1]";
        assert_eq!(run_source(src).unwrap(), Object::Int(20));
    }

    #[test]
    fn 数组下标赋值就地修改() {
        let src = "变量 组 = [1, 2, 3]\n组[1] = 99\n组[1]";
        assert_eq!(run_source(src).unwrap(), Object::Int(99));
    }

    #[test]
    fn 数组越界读取报错() {
        assert!(run_source("变量 组 = [1]\n组[5]").is_err());
    }

    #[test]
    fn 字典成员访问与下标等价() {
        let src = "变量 表 = {\"宽\": 3, \"高\": 4}\n表.宽";
        assert_eq!(run_source(src).unwrap(), Object::Int(3));
        let src2 = "变量 表 = {\"宽\": 3, \"高\": 4}\n表 的 高";
        assert_eq!(run_source(src2).unwrap(), Object::Int(4));
    }

    #[test]
    fn 字典成员赋值() {
        let src = "变量 表 = {\"宽\": 3}\n表.宽 = 30\n表[\"宽\"]";
        assert_eq!(run_source(src).unwrap(), Object::Int(30));
        let src2 = "变量 表 = {}\n表.新键 = 7\n表.新键";
        assert_eq!(run_source(src2).unwrap(), Object::Int(7));
    }

    #[test]
    fn 字典缺失成员报错() {
        assert!(run_source("变量 表 = {}\n表.无").is_err());
    }

    #[test]
    fn 成员访问参与运算与函数() {
        let src = "变量 表 = {\"宽\": 3, \"高\": 4}\n表.宽 乘 表.高";
        assert_eq!(run_source(src).unwrap(), Object::Int(12));
        let src2 = "函数 面积(任意 表)\n  返回 表.宽 乘 表.高\n结束\n面积({\"宽\": 5, \"高\": 6})";
        assert_eq!(run_source(src2).unwrap(), Object::Int(30));
    }

    #[test]
    fn 非容器成员访问报错() {
        assert!(run_source("变量 甲 = 1\n甲.字段").is_err());
    }

    #[test]
    fn 数组与字符串切片() {
        let src = "变量 组 = [1, 2, 3, 4]\n组[1:3]";
        match run_source(src).unwrap() {
            Object::Array(a) => assert_eq!(*a.0.borrow(), vec![Object::Int(2), Object::Int(3)]),
            other => panic!("应为数组，实际 {other:?}"),
        }
        assert_eq!(
            run_source("\"凡语言编程\"[1:3]").unwrap(),
            Object::string("语言")
        );
        // 省略边界。
        let src2 = "变量 组 = [1, 2, 3]\n组[:2]";
        assert!(matches!(run_source(src2).unwrap(), Object::Array(_)));
    }

    #[test]
    fn 字符串下标产出字符() {
        assert_eq!(run_source("\"凡语言\"[1]").unwrap(), Object::Char('语'));
    }

    #[test]
    fn 字典字面量与按键读取() {
        let src = "变量 表 = {\"甲\": 1, \"乙\": 2}\n表[\"乙\"]";
        assert_eq!(run_source(src).unwrap(), Object::Int(2));
    }

    #[test]
    fn 字典按键写入与缺失键返回空() {
        let src = "变量 表 = {\"甲\": 1}\n表[\"乙\"] = 2\n表[\"乙\"]";
        assert_eq!(run_source(src).unwrap(), Object::Int(2));
        assert_eq!(
            run_source("变量 表 = {\"甲\": 1}\n表[\"无\"]").unwrap(),
            Object::Nil
        );
    }

    #[test]
    fn 遍历数组带序号() {
        let src = "变量 和 = 0\n遍历 [1, 2, 3, 4] 中的 元素 序号\n  和 = 和 加 元素\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(10));
    }

    #[test]
    fn 遍历数组单变量() {
        let src = "变量 和 = 0\n遍历 [1, 2, 3] 中的 元素\n  和 = 和 加 元素\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(6));
    }

    #[test]
    fn 遍历字符串产出单字符字符串() {
        let src = "变量 拼接 = \"\"\n遍历 \"凡语\" 中的 字\n  拼接 = 拼接 加 字\n结束\n拼接";
        assert_eq!(run_source(src).unwrap(), Object::string("凡语"));
    }

    #[test]
    fn 遍历字典键值() {
        let src = "变量 总和 = 0\n遍历 {\"甲\": 1, \"乙\": 2} 中的 键 值\n  总和 = 总和 加 值\n结束\n总和";
        assert_eq!(run_source(src).unwrap(), Object::Int(3));
    }

    #[test]
    fn 跳出提前结束遍历() {
        let src = "变量 和 = 0\n遍历 [1, 2, 3, 4] 中的 元素\n  如果 元素 大于 2 那么\n    跳出\n  结束\n  和 = 和 加 元素\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(3));
    }

    #[test]
    fn 继续跳过本轮() {
        let src = "变量 和 = 0\n遍历 [1, 2, 3, 4] 中的 元素\n  如果 元素 等于 2 那么\n    继续\n  结束\n  和 = 和 加 元素\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(8));
    }

    #[test]
    fn while循环内跳出与继续() {
        let src = "变量 和 = 0\n变量 序号 = 0\n当 序号 小于 10 循环\n  序号 = 序号 加 1\n  如果 序号 等于 5 那么\n    继续\n  结束\n  如果 序号 大于 7 那么\n    跳出\n  结束\n  和 = 和 加 序号\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(23));
    }

    #[test]
    fn 跳出只能出现在循环内() {
        let (program, _) = parse_program("跳出");
        let result = compile_program(&program);
        assert!(result.is_err_and(|msg| msg.contains("跳出")));
    }

    #[test]
    fn 继续只能出现在循环内() {
        let (program, _) = parse_program("继续");
        let result = compile_program(&program);
        assert!(result.is_err_and(|msg| msg.contains("继续")));
    }

    #[test]
    fn 闭包捕获外层变量并在帧返回后保持() {
        let src = "函数 造计数器()\n  变量 数 = 0\n  函数 增加()\n    数 = 数 加 1\n    返回 数\n  结束\n  返回 增加\n结束\n\
                   变量 计数 = 造计数器()\n计数()";
        assert_eq!(run_source(src).unwrap(), Object::Int(1));
        // 同一闭包多次调用，upvalue 状态持续累积。
        let src2 = "函数 造计数器()\n  变量 数 = 0\n  函数 增加()\n    数 = 数 加 1\n    返回 数\n  结束\n  返回 增加\n结束\n\
                    变量 计数 = 造计数器()\n计数()\n计数()\n计数()";
        assert_eq!(run_source(src2).unwrap(), Object::Int(3));
    }

    #[test]
    fn 两个闭包实例各自独立持有upvalue() {
        let src = "函数 造计数器()\n  变量 数 = 0\n  函数 增加()\n    数 = 数 加 1\n    返回 数\n  结束\n  返回 增加\n结束\n\
                   变量 甲 = 造计数器()\n变量 乙 = 造计数器()\n甲()\n甲()\n乙()";
        assert_eq!(run_source(src).unwrap(), Object::Int(1));
    }

    #[test]
    fn 多个闭包共享同一可变upvalue() {
        let src = "函数 造对()\n  变量 共享 = 10\n  函数 读()\n    返回 共享\n  结束\n\
                   函数 写(整数 值)\n    共享 = 值\n  结束\n  返回 读, 写\n结束\n\
                   变量 读、写 = 造对()\n写(99)\n读()";
        assert_eq!(run_source(src).unwrap(), Object::Int(99));
    }

    #[test]
    fn 跨多层嵌套捕获参数与局部() {
        let src = "函数 外层(整数 基数)\n  函数 中层()\n    函数 内层(整数 增量)\n      返回 基数 加 增量\n    结束\n    返回 内层\n  结束\n  返回 中层()\n结束\n\
                   变量 加五 = 外层(5)\n加五(10)";
        assert_eq!(run_source(src).unwrap(), Object::Int(15));
    }

    #[test]
    fn 闭包读取外层变量不修改时仍可访问() {
        let src = "函数 配()\n  变量 前缀 = 100\n  函数 取(整数 偏移)\n    返回 前缀 加 偏移\n  结束\n  返回 取\n结束\n\
                    变量 取 = 配()\n取(23)";
        assert_eq!(run_source(src).unwrap(), Object::Int(123));
    }

    #[test]
    fn 后缀自增自减返回旧值并写回() {
        // 后缀：表达式结果是旧值，变量写回新值。
        let src = "变量 次数 = 5\n变量 旧 = 次数++\n旧";
        assert_eq!(run_source(src).unwrap(), Object::Int(5));
        let src2 = "变量 次数 = 5\n变量 旧 = 次数++\n次数";
        assert_eq!(run_source(src2).unwrap(), Object::Int(6));
        let src3 = "变量 次数 = 5\n次数--\n次数";
        assert_eq!(run_source(src3).unwrap(), Object::Int(4));
    }

    #[test]
    fn 自增在循环中累加() {
        let src = "变量 和 = 0\n变量 i = 0\n当 i 小于 3 循环\n  i++\n  和 = 和 加 i\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(6));
    }

    #[test]
    fn 插值字符串变量与表达式() {
        let src = "变量 名称 = \"凡语言\"\n\"你好，$名称\"";
        assert_eq!(run_source(src).unwrap(), Object::string("你好，凡语言"));

        let src2 = "变量 数量 = 3\n\"共 ${数量 乘 2} 个\"";
        assert_eq!(run_source(src2).unwrap(), Object::string("共 6 个"));
    }

    #[test]
    fn 插值字符串相邻与空值() {
        let src = "变量 a = 1\n变量 b = 2\n\"$a$b\"";
        assert_eq!(run_source(src).unwrap(), Object::string("12"));

        let src2 = "变量 x = 空\n\"值：$x\"";
        assert_eq!(run_source(src2).unwrap(), Object::string("值：空"));
    }

    #[test]
    fn 插值字符串普通美元符号与转义() {
        let src = "\"价格 $100\"";
        assert_eq!(run_source(src).unwrap(), Object::string("价格 $100"));

        let src2 = "变量 x = 1\n\"\\$x 不是 $x\"";
        assert_eq!(run_source(src2).unwrap(), Object::string("$x 不是 1"));
    }

    #[test]
    fn 判断值匹配多候选与默认分支() {
        let src = "函数 归类(整数 码)\n\
                    判断 码\n\
                        为 200 则 返回 \"成功\"\n\
                        为 301、302 时 返回 \"重定向\"\n\
                        为 404\n 返回 \"未找到\"\n\
                        其他 则 返回 \"其他\"\n\
                    结束\n结束\n\
                    归类(302)";
        assert_eq!(run_source(src).unwrap(), Object::string("重定向"));
        assert_eq!(
            run_source(&src.replace("归类(302)", "归类(500)")).unwrap(),
            Object::string("其他")
        );
        assert_eq!(
            run_source(&src.replace("归类(302)", "归类(404)")).unwrap(),
            Object::string("未找到")
        );
    }

    #[test]
    fn 判断守卫分支按顺序短路() {
        let src = "函数 描述(整数 分)\n\
                    判断\n\
                        当 分 大于等于 90 则 返回 \"优\"\n\
                        当 分 大于等于 60 时 返回 \"及格\"\n\
                        其他\n 返回 \"不及格\"\n\
                    结束\n结束\n\
                    描述(70)";
        assert_eq!(run_source(src).unwrap(), Object::string("及格"));
        assert_eq!(
            run_source(&src.replace("描述(70)", "描述(30)")).unwrap(),
            Object::string("不及格")
        );
    }

    #[test]
    fn 判断无命中且无默认落空为空() {
        let src = "变量 结果 = \"初始\"\n\
                    判断 2\n 为 1 则 结果 = \"一\"\n 结束\n结果";
        assert_eq!(run_source(src).unwrap(), Object::string("初始"));
    }

    #[test]
    fn 判断分支体可含多条语句() {
        let src = "函数 累计(整数 档)\n 变量 总和 = 0\n\
                    判断 档\n\
                        为 1 则\n 总和 = 总和 加 10\n 总和 = 总和 加 5\n\
                        为 2 则\n 总和 = 总和 加 1\n\
                        其他 则 总和 = 总和 减 1\n\
                    结束\n 返回 总和\n结束\n\
                    累计(1)";
        assert_eq!(run_source(src).unwrap(), Object::Int(15));
    }

    #[test]
    fn 遍历函数返回的数组用动态标签() {
        let src = "函数 造数组()\n 返回 [10, 20, 30]\n结束\n\
                    变量 和 = 0\n遍历 造数组() 中的 元素\n 和 = 和 加 元素\n结束\n和";
        assert_eq!(run_source(src).unwrap(), Object::Int(60));
    }

    #[test]
    fn 动态标签按运行期实际类型分派字符串与字典() {
        let src = "函数 取串()\n 返回 \"ab\"\n结束\n\
                    变量 拼 = \"\"\n遍历 取串() 中的 字\n 拼 = 拼 加 字\n结束\n拼";
        assert_eq!(run_source(src).unwrap(), Object::string("ab"));

        let src2 = "函数 取字典()\n 返回 {\"甲\": 1, \"乙\": 2}\n结束\n\
                    变量 和 = 0\n遍历 取字典() 中的 键 值\n 和 = 和 加 值\n结束\n和";
        assert_eq!(run_source(src2).unwrap(), Object::Int(3));
    }

    #[test]
    fn 复合赋值四则运算写回() {
        let src = "变量 x = 10\nx += 3\nx";
        assert_eq!(run_source(src).unwrap(), Object::Int(13));
        let src3 = "变量 x = 10\nx -= 4\nx";
        assert_eq!(run_source(src3).unwrap(), Object::Int(6));
        let src4 = "变量 x = 6\nx *= 7\nx";
        assert_eq!(run_source(src4).unwrap(), Object::Int(42));
        let src5 = "变量 s = \"a\"\ns += \"b\"\ns";
        assert_eq!(run_source(src5).unwrap(), Object::string("ab"));
    }

    #[test]
    fn 字段下标读改写在两种codegen下结果一致() {
        let source = r#"
变量 列表 = [1, 2]
列表[0] += 4
列表[1] *= 3
变量 旧 = 列表[0]++
变量 新 = ++列表[1]
变量 映射 = {"计数": 1}
映射["计数"] += 2
映射["计数"]--
[列表[0], 列表[1], 映射["计数"], 旧, 新]
"#;
        assert_run_both(
            source,
            Object::array(vec![
                Object::Int(6),
                Object::Int(7),
                Object::Int(2),
                Object::Int(5),
                Object::Int(7),
            ]),
        );

        let nested = r#"
变量 矩阵 = [[1]]
矩阵[0][0] += 2
矩阵[0][0]++
矩阵[0][0]
"#;
        assert_run_both(nested, Object::Int(4));
    }

    #[test]
    fn vm读改写目标只求值一次() {
        let source = r#"
定义 模型 调用记录
    属性 整数 值
    属性 整数 次数
结束
函数 取索引(调用记录 记录) -> 整数
    记录.次数 += 1
    返回 0
结束
函数 取对象(调用记录 记录) -> 调用记录
    记录.次数 += 1
    返回 记录
结束
变量 记录 = 调用记录()
记录.值 = 5
记录.次数 = 0
变量 列表 = [10]
列表[取索引(记录)] += 2
取对象(记录).值++
[列表[0], 记录.值, 记录.次数]
"#;
        assert_run_both(
            source,
            Object::array(vec![Object::Int(12), Object::Int(6), Object::Int(2)]),
        );
    }

    #[test]
    fn vm复合赋值先读旧值再求右值并写回捕获地址() {
        let source = r#"
定义 模型 状态
    属性 任意 列表
    属性 任意 新列表
    属性 整数 下标
结束
函数 替换(状态 s) -> 整数
    变量 当前 = s.列表
    当前[0] = 10
    s.列表 = s.新列表
    s.下标 = 1
    返回 2
结束
变量 s = 状态()
s.列表 = [1]
s.新列表 = [100]
s.下标 = 0
变量 原列表 = s.列表
s.列表[s.下标] += 替换(s)
[原列表[0], s.列表[0], s.下标]
"#;
        assert_run_both(
            source,
            Object::array(vec![Object::Int(3), Object::Int(100), Object::Int(1)]),
        );
    }

    #[test]
    fn vm字段下标读改写保留运行时错误() {
        assert_error_both("变量 列表 = [1]\n列表[2] += 1", "下标越界");
        assert_error_both("变量 映射 = {}\n映射[[1]] += 1", "字典键");
        assert_error_both(
            "定义 模型 计数器\n属性 整数 值\n结束\n变量 c = 计数器()\nc.不存在 += 1",
            "没有字段或方法",
        );
    }

    #[test]
    fn 数组字面量展开与拼接() {
        let src = "变量 前 = [1, 2]\n变量 后 = [4, 5]\n[0, ...前, 3, ...后]";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![
                Object::Int(0),
                Object::Int(1),
                Object::Int(2),
                Object::Int(3),
                Object::Int(4),
                Object::Int(5),
            ])
        );
        let src2 = "变量 数列 = [3, 1, 4]\n[...数列]";
        assert_eq!(
            run_source(src2).unwrap(),
            Object::array(vec![Object::Int(3), Object::Int(1), Object::Int(4)])
        );
    }

    #[test]
    fn 调用实参展开传入可变参数() {
        let src = "函数 求和(整数... 数)\n 变量 总 = 0\n\
                    遍历 数 中的 n\n 总 = 总 加 n\n结束\n 返回 总\n结束\n\
                    求和(...[1, 2, 3], ...[4, 5])";
        assert_eq!(run_source(src).unwrap(), Object::Int(15));
    }

    #[test]
    fn 字典字面量展开后写覆盖同名键() {
        let src = "变量 基础 = {\"a\": 1, \"b\": 2}\n\
                    变量 覆盖 = {\"b\": 9, \"c\": 3}\n\
                    变量 合并 = {...基础, ...覆盖}\n\
                    合并[\"b\"]";
        assert_eq!(run_source(src).unwrap(), Object::Int(9));
        let src2 = "变量 基础 = {\"a\": 1, \"b\": 2}\n\
                    变量 覆盖 = {\"b\": 9, \"c\": 3}\n\
                    ({...基础, ...覆盖})[\"a\"]";
        assert_eq!(run_source(src2).unwrap(), Object::Int(1));
    }

    #[test]
    fn 顶层函数提升支持前置引用() {
        // 跑测试 定义在前、求和函数 定义在后，但调用发生在所有顶层声明完成之后，
        // 函数提升应使前置引用解析到正确槽位，与 tree 模块作用域一致。
        let src = "函数 跑测试()\n 返回 求和函数(...[1, 2], ...[3, 4])\n结束\n\
                    函数 求和函数(整数... 数)\n 变量 总 = 0\n\
                    遍历 数 中的 n\n 总 = 总 加 n\n结束\n 返回 总\n结束\n\
                    跑测试()";
        assert_eq!(run_source(src).unwrap(), Object::Int(10));
    }

    #[test]
    fn 隐式接收者调用等价点成员调用() {
        // `包 算(21)` 等价于 `包.算(21)`：取接收者的同名成员函数后以显式实参调用。
        // 隐式接收者调用由 parser 在顶层表达式语句识别，故被测调用置于末行。
        let src = "函数 翻倍(整数 x)\n 返回 x 乘 2\n结束\n\
                    变量 包 = {\"算\": 翻倍}\n\
                    包 算(21)\n";
        assert_eq!(run_source(src).unwrap(), Object::Int(42));
    }

    #[test]
    fn 通过表达式在模块作用域内解析裸名() {
        // 通过 工具 加倍(3)：裸名 加倍 解析为模块 工具 的导出成员后调用。
        let src = "变量 工具 = {}\n\
                    函数 加倍(整数 x)\n 返回 x 乘 2\n结束\n\
                    工具.加倍 = 加倍\n\
                    通过 工具 加倍(21)\n";
        assert_eq!(run_source(src).unwrap(), Object::Int(42));
    }

    #[test]
    fn 模型复合字面量实例化并按字段填充() {
        let src = "定义 模型 坐标\n 公开 属性 整数 横向\n 公开 属性 整数 纵向\n结束\n\
                    变量 p = 坐标{横向: 3, 纵向: 4}\np.横向\n";
        assert_eq!(run_source(src).unwrap(), Object::Int(3));
        let src2 = "定义 模型 坐标\n 公开 属性 整数 横向\n 公开 属性 整数 纵向\n结束\n\
                    变量 p = 坐标{横向: 9}\np.纵向\n";
        assert_eq!(run_source(src2).unwrap(), Object::Nil);
    }

    #[test]
    fn 模型字段可经成员赋值修改() {
        let src = "定义 模型 账户\n 属性 整数 余额\n结束\n\
                    变量 a = 账户{余额: 100}\na.余额 = 250\na.余额\n";
        assert_eq!(run_source(src).unwrap(), Object::Int(250));
    }

    #[test]
    fn 模型嵌入字段提升与嵌套复合字面量() {
        let src = "定义 模型 动物\n 公开 属性 字符串 名字\n结束\n\
                    定义 模型 狗窝\n 公开 属性 字符串 地址\n 嵌入 动物\n结束\n\
                    变量 w = 狗窝{地址: \"北京\", 动物: 动物{名字: \"旺财\"}}\n\
                    w.动物.名字\n";
        assert_eq!(run_source(src).unwrap(), Object::string("旺财"));
        // 嵌入字段提升：直接经宿主访问被嵌入模型的字段。
        let src2 = "定义 模型 动物\n 公开 属性 字符串 名字\n结束\n\
                    定义 模型 狗窝\n 公开 属性 字符串 地址\n 嵌入 动物\n结束\n\
                    变量 w = 狗窝{地址: \"北京\", 动物: 动物{名字: \"旺财\"}}\n\
                    w.名字\n";
        assert_eq!(run_source(src2).unwrap(), Object::string("旺财"));
    }

    #[test]
    fn 模型方法访问自己并支持方法链() {
        let src = "定义 模型 坐标\n 公开 属性 整数 横向\n 公开 属性 整数 纵向\n结束\n\
                    定义 坐标 的 方法 和() -> 整数\n 返回 自己.横向 加 自己.纵向\n结束\n\
                    坐标{横向: 3, 纵向: 4}.和()\n";
        assert_eq!(run_source(src).unwrap(), Object::Int(7));
    }

    #[test]
    fn 模型方法可修改自己的字段() {
        let src = "定义 模型 计数器\n 属性 整数 次数\n结束\n\
                    定义 计数器 的 方法 累加(整数 增量)\n 自己.次数 = 自己.次数 加 增量\n结束\n\
                    变量 c = 计数器{次数: 0}\nc.累加(5)\nc.累加(7)\nc.次数\n";
        assert_eq!(run_source(src).unwrap(), Object::Int(12));
    }

    #[test]
    fn 类名构造触发初始化方法() {
        let src = "定义 模型 点\n 属性 整数 横\n 属性 整数 纵\n结束\n\
                    定义 点 的 方法 初始化(整数 横, 整数 纵)\n 自己.横 = 横\n 自己.纵 = 纵\n结束\n\
                    变量 p = 点(3, 4)\np.横 加 p.纵\n";
        assert_eq!(run_source(src).unwrap(), Object::Int(7));
    }

    #[test]
    fn 嵌入模型的方法可在宿主实例上提升调用() {
        let src = "定义 模型 基础\n 属性 字符串 编号\n结束\n\
                    定义 基础 的 方法 初始化(字符串 编号)\n 自己.编号 = 编号\n结束\n\
                    定义 基础 的 方法 描述() -> 字符串\n 返回 \"部件:\" 加 自己.编号\n结束\n\
                    定义 模型 整机\n 嵌入 基础\n 属性 字符串 型号\n结束\n\
                    定义 整机 的 方法 初始化(字符串 编号, 字符串 型号)\n 自己.编号 = 编号\n 自己.型号 = 型号\n结束\n\
                    变量 m = 整机(\"001\", \"X1\")\nm.描述()\n";
        assert_eq!(run_source(src).unwrap(), Object::string("部件:001"));
    }

    #[test]
    fn 基本类型扩展方法绑定接收者() {
        let src = "定义 字符串 的 方法 感叹() -> 字符串\n 返回 自己 加 \"!\"\n结束\n\
                    \"你好\".感叹()\n";
        assert_eq!(run_source(src).unwrap(), Object::string("你好!"));
    }

    #[test]
    fn 基本类型扩展方法支持默认参数与裸函数调用() {
        let src = "函数 包裹(字符串 文本, 字符串 前后 = \"[\") -> 字符串\n 返回 前后 加 文本 加 \"]\"\n结束\n\
                    定义 字符串 的 方法 包装(字符串 前后 = \"<\") -> 字符串\n 返回 包裹(自己, 前后)\n结束\n\
                    \"x\".包装()\n";
        assert_eq!(run_source(src).unwrap(), Object::string("<x]"));
        let src2 = "函数 包裹(字符串 文本, 字符串 前后 = \"[\") -> 字符串\n 返回 前后 加 文本 加 \"]\"\n结束\n\
                    定义 字符串 的 方法 包装(字符串 前后 = \"<\") -> 字符串\n 返回 包裹(自己, 前后)\n结束\n\
                    \"x\".包装(\"(\")\n";
        assert_eq!(run_source(src2).unwrap(), Object::string("(x]"));
    }

    #[test]
    fn 稍后按后进先出在函数返回前执行() {
        let src = "定义 原生(\"append\") 函数 追加(数组 记录, 任意 项)\n 返回 空\n结束\n\
                    函数 执行()\n 变量 记录 = []\n\
                    稍后 函数()\n 记录 = 追加(记录, \"第二\")\n 结束\n\
                    稍后 函数()\n 记录 = 追加(记录, \"第一\")\n 结束\n\
                    返回 记录\n结束\n执行()\n";
        assert_eq!(
            run_with_natives(src).unwrap(),
            Object::array(vec![Object::string("第一"), Object::string("第二")])
        );
    }

    #[test]
    fn 稍后的实参取登记时刻的值() {
        let src = "定义 原生(\"append\") 函数 追加(数组 记录, 任意 项)\n 返回 空\n结束\n\
                    变量 抓到 = []\n\
                    函数 接收(任意 项)\n 抓到 = 追加(抓到, 项)\n结束\n\
                    函数 执行()\n 变量 文本 = \"旧\"\n\
                    稍后 接收(文本)\n 文本 = \"新\"\n结束\n\
                    执行()\n 抓到\n";
        assert_eq!(
            run_with_natives(src).unwrap(),
            Object::array(vec![Object::string("旧")])
        );
    }

    #[test]
    fn 稍后支持函数字面量并按后进先出执行() {
        let src = "定义 原生(\"append\") 函数 追加(数组 记录, 任意 项)\n 返回 空\n结束\n\
                    函数 执行()\n 变量 记录 = []\n\
                    稍后 函数()\n 记录 = 追加(记录, \"第二\")\n 结束\n\
                    稍后 函数()\n 记录 = 追加(记录, \"第一\")\n 结束\n\
                    返回 记录\n结束\n执行()\n";
        assert_eq!(
            run_with_natives(src).unwrap(),
            Object::array(vec![Object::string("第一"), Object::string("第二")])
        );
    }

    #[test]
    fn 崩溃被稍后中的恢复接管并可读错误消息() {
        let src = "变量 拿到 = 空\n\
                    函数 执行()\n\
                    稍后 函数()\n 拿到 = 恢复()\n 结束\n\
                    崩溃了(\"磁盘满\")\n结束\n\
                    执行()\n 拿到.消息\n";
        assert_eq!(run_with_natives(src).unwrap(), Object::string("磁盘满"));
    }

    #[test]
    fn 未恢复的崩溃向上抛到顶层并报错() {
        let src = "函数 执行()\n 崩溃了(\"炸了\")\n结束\n执行()\n";
        let err = run_with_natives(src).unwrap_err();
        assert!(err.message.contains("未恢复的崩溃"), "实际：{err}");
        assert!(err.message.contains("炸了"), "实际：{err}");
    }

    #[test]
    fn 崩溃了透传错误对象并保留错误码() {
        // run_with_natives 仅注册英文原生名，故这里用 error 而非中文别名 错误。
        let src = "变量 拿到 = 空\n\
                    函数 执行()\n\
                    稍后 函数()\n 拿到 = 恢复()\n 结束\n\
                    崩溃了(error(\"磁盘满\", \"IO_FULL\"))\n结束\n\
                    执行()\n 拿到.错误码\n";
        assert_eq!(run_with_natives(src).unwrap(), Object::string("IO_FULL"));
        let src_msg = "变量 拿到 = 空\n\
                    函数 执行()\n\
                    稍后 函数()\n 拿到 = 恢复()\n 结束\n\
                    崩溃了(error(\"磁盘满\", \"IO_FULL\"))\n结束\n\
                    执行()\n 拿到.消息\n";
        assert_eq!(run_with_natives(src_msg).unwrap(), Object::string("磁盘满"));
    }

    #[test]
    fn 错误对象成员访问() {
        let src = "定义 原生(\"error\") 函数 错误(任意 消息)\n 返回 空\n结束\n\
                    变量 e = 错误(\"磁盘满\")\ne.消息\n";
        assert_eq!(run_with_natives(src).unwrap(), Object::string("磁盘满"));
    }

    #[test]
    fn 外层稍后恢复内层上抛的崩溃且稍后顺序正确() {
        let src = "定义 原生(\"append\") 函数 追加(数组 记录, 任意 项)\n 返回 空\n结束\n\
                    变量 记录 = []\n\
                    函数 加记录(任意 项)\n 记录 = 追加(记录, 项)\n结束\n\
                    函数 内层()\n\
                    稍后 加记录(\"内层\")\n\
                    崩溃了(\"x\")\n结束\n\
                    函数 外层()\n\
                    稍后 加记录(\"外层\")\n\
                    稍后 函数()\n 变量 e = 恢复()\n 加记录(e.消息)\n 结束\n\
                    内层()\n结束\n\
                    外层()\n 记录\n";
        assert_eq!(
            run_with_natives(src).unwrap(),
            Object::array(vec![
                Object::string("内层"),
                Object::string("x"),
                Object::string("外层"),
            ])
        );
    }

    #[test]
    fn 是关键字判定基本类型与模型接口() {
        let src = "接口 说话者\n 方法 说话() -> 字符串\n结束\n\
                    定义 模型 石狗\n 属性 字符串 名\n结束\n\
                    定义 石狗 的 方法 说话() -> 字符串\n 返回 \"石汪\"\n结束\n\
                    变量 谁 = 石狗{名: \"石\"}\n\
                    变量 结果 = [谁 是 石狗, 谁 是 说话者, 谁 是 字符串, \"x\" 是 字符串, 1 是 整数]\n\
                    结果\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(false),
                Object::Bool(true),
                Object::Bool(true),
            ])
        );
    }

    #[test]
    fn 是关键字对空值满足任意接口() {
        let src = "接口 说话者\n 方法 说话() -> 字符串\n结束\n\
                    变量 谁 = 空\n 谁 是 说话者\n";
        assert_eq!(run_source(src).unwrap(), Object::Bool(true));
    }

    #[test]
    fn 转为接口成功返回值与真() {
        let src = "接口 说话者\n 方法 说话() -> 字符串\n结束\n\
                    定义 模型 石狗\n 属性 字符串 名\n结束\n\
                    定义 石狗 的 方法 说话() -> 字符串\n 返回 \"石汪\"\n结束\n\
                    变量 s、ok = 石狗{名: \"石\"} 转为 说话者\n [s.说话(), ok]\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![Object::string("石汪"), Object::Bool(true)])
        );
    }

    #[test]
    fn 转为接口失败返回空与假() {
        let src = "接口 说话者\n 方法 说话() -> 字符串\n结束\n\
                    变量 n、ok = 42 转为 说话者\n [n, ok]\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![Object::Nil, Object::Bool(false)])
        );
    }

    #[test]
    fn 转为基本类型按值转换() {
        let src = "变量 n、ok1 = \"42\" 转为 整数\n\
                    变量 s、ok2 = 65 转为 字符串\n\
                    变量 bad、ok3 = \"abc\" 转为 整数\n\
                    [n, ok1, s, ok2, bad, ok3]\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![
                Object::Int(42),
                Object::Bool(true),
                Object::string("65"),
                Object::Bool(true),
                Object::Nil,
                Object::Bool(false),
            ])
        );
    }

    #[test]
    fn 嵌入接口展平后满足判定() {
        let src = "接口 说话者\n 方法 说话() -> 字符串\n结束\n\
                    接口 命名者\n 方法 取名() -> 字符串\n结束\n\
                    接口 有名的说话者\n 嵌入 说话者\n 嵌入 命名者\n结束\n\
                    定义 模型 鹦鹉\n 属性 字符串 名\n结束\n\
                    定义 鹦鹉 的 方法 说话() -> 字符串\n 返回 \"你好\"\n结束\n\
                    定义 鹦鹉 的 方法 取名() -> 字符串\n 返回 自己.名\n结束\n\
                    变量 鸟 = 鹦鹉{名: \"小彩\"}\n 鸟 是 有名的说话者\n";
        assert_eq!(run_source(src).unwrap(), Object::Bool(true));
    }

    #[test]
    fn 原生类型扩展方法满足接口() {
        let src = "接口 可问候\n 方法 问候() -> 字符串\n结束\n\
                    定义 字符串 的 方法 问候() -> 字符串\n 返回 \"你好，\" 加 自己\n结束\n\
                    定义 原生(\"append\") 函数 追加(数组 记录, 任意 项)\n 返回 空\n结束\n\
                    变量 记录 = []\n 记录 = 追加(记录, \"凡\" 是 可问候)\n 记录\n";
        assert_eq!(
            run_with_natives(src).unwrap(),
            Object::array(vec![Object::Bool(true)])
        );
    }

    #[test]
    fn 自定义命名类型构造与身份判断() {
        let src = "类型 状态 整数\n\
                    变量 s = 状态(1)\n\
                    [s 是 状态, s 是 整数, s 等于 1]\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(true),
            ])
        );
    }

    #[test]
    fn 命名类型严格身份与转为() {
        let src = "类型 状态 整数\n\
                    变量 s、ok1 = 1 转为 状态\n\
                    变量 坏、ok2 = \"x\" 转为 状态\n\
                    [ok1, s 是 状态, ok2, 坏]\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(false),
                Object::Nil,
            ])
        );
    }

    #[test]
    fn 命名类型按底层参与运算() {
        let src = "类型 状态 整数\n\
                    常量 状态 有效 = 状态(1)\n\
                    [有效 加 1, 有效 等于 1]\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![Object::Int(2), Object::Bool(true)])
        );
    }

    #[test]
    fn 命名类型的扩展方法与底层方法() {
        let src = "类型 姓名 字符串\n\
                    定义 姓名 的 方法 问候(任意 自己) -> 字符串\n 返回 \"你好，\" 加 自己\n结束\n\
                    变量 n = 姓名(\"凡\")\n\
                    [n.问候(), n 是 姓名, n 是 字符串, n 等于 \"凡\"]\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![
                Object::string("你好，凡"),
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(true),
            ])
        );
    }

    #[test]
    fn 联合命名类型接受任一成员() {
        let src = "定义 类型 标识 为 整数 或 字符串\n\
                    变量 a、ok1 = 42 转为 标识\n\
                    变量 b、ok2 = \"号\" 转为 标识\n\
                    变量 坏、ok3 = 真 转为 标识\n\
                    [ok1, a, ok2, b, ok3, 1 是 标识, 真 是 标识]\n";
        assert_eq!(
            run_source(src).unwrap(),
            Object::array(vec![
                Object::Bool(true),
                Object::named("标识", Object::Int(42)),
                Object::Bool(true),
                Object::named("标识", Object::string("号")),
                Object::Bool(false),
                Object::Bool(true),
                Object::Bool(false),
            ])
        );
    }

    #[test]
    fn 标签替换函数实现() {
        let src = "定义 原生(\"tag.tagRegisterHandler\") 函数 注册(字符串 名，任意 处理)\n 返回 空\n结束\n\
                    函数 新实现()\n 返回 \"来自标签处理器\"\n结束\n\
                    函数 自定义处理(任意 上下文)\n 上下文.替换实现(新实现)\n结束\n\
                    注册(\"自定义标记\", 自定义处理)\n\
                    @自定义标记(\"参数\")\n 定义 函数 被测()\n 返回 空\n结束\n\
                    被测()\n";
        assert_eq!(
            run_hir_native_execution_parity(src).unwrap(),
            Object::string("来自标签处理器")
        );
    }

    #[test]
    fn 标签读取位置与命名字段() {
        let src = "定义 原生(\"tag.tagRegisterHandler\") 函数 注册(字符串 名，任意 处理)\n 返回 空\n结束\n\
                    模型 路由信息\n 属性 值\n 属性 请求方法\n结束\n\
                    函数 路由处理(任意 上下文)\n 变量 结果 = 函数()\n 返回 上下文.标签.请求方法 加 \":\" 加 上下文.标签.值\n 结束\n 上下文.替换实现(结果)\n结束\n\
                    注册(\"路由信息\", 路由处理)\n\
                    @路由信息(\"/用户\", 请求方法 = \"POST\")\n 定义 函数 创建用户()\n 返回 空\n结束\n\
                    创建用户()\n";
        assert_eq!(
            run_hir_native_execution_parity(src).unwrap(),
            Object::string("POST:/用户")
        );
    }

    #[test]
    fn 未注册标签静默忽略() {
        let src = "@不存在的标签\n 定义 函数 普通函数()\n 返回 7\n结束\n 普通函数()\n";
        assert_eq!(run_hir_execution_parity(src).unwrap(), Object::Int(7));
    }

    #[test]
    fn 连续标签包装顺序() {
        let src = "定义 原生(\"tag.tagRegisterHandler\") 函数 注册(字符串 名，任意 处理)\n 返回 空\n结束\n\
                    模型 第一标记\n 属性 值\n结束\n\
                    模型 第二标记\n 属性 值\n结束\n\
                    函数 第一处理(任意 上下文)\n 变量 新实现 = 函数(整数 基数) -> 整数\n 返回 基数 加 10\n 结束\n 上下文.替换实现(新实现)\n结束\n\
                    函数 第二处理(任意 上下文)\n 变量 原实现 = 上下文.当前实现\n 变量 新实现 = 函数(整数 基数) -> 整数\n 返回 原实现(基数) 加 1\n 结束\n 上下文.替换实现(新实现)\n结束\n\
                    注册(\"第一标记\", 第一处理)\n 注册(\"第二标记\", 第二处理)\n\
                    @第一标记\n @第二标记\n 定义 函数 连续标签函数(整数 基数) -> 整数\n 返回 基数\n结束\n\
                    连续标签函数(31)\n";
        assert_eq!(
            run_hir_native_execution_parity(src).unwrap(),
            Object::Int(42)
        );
    }

    #[test]
    fn 模型上的标签静默忽略() {
        let src = "@某标记\n 模型 盒子\n 属性 值\n结束\n 变量 b = 盒子{值: 1}\n b.值\n";
        assert_eq!(run_hir_execution_parity(src).unwrap(), Object::Int(1));
    }

    #[test]
    fn 局部函数标签在绑定槽上执行替换() {
        let src = "定义 原生(\"tag.tagRegisterHandler\") 函数 注册(字符串 名，任意 处理)\n 返回 空\n结束\n\
                    函数 新实现()\n 返回 9\n结束\n\
                    函数 处理(任意 上下文)\n 上下文.替换实现(新实现)\n结束\n\
                    注册(\"局部标记\", 处理)\n\
                    定义 函数 外层()\n @局部标记\n 函数 本地()\n 返回 1\n结束\n 返回 本地()\n结束\n\
                    外层()\n";
        assert_eq!(
            run_hir_native_execution_parity(src).unwrap(),
            Object::Int(9)
        );
    }

    #[test]
    fn 内建参数不足返回错误而非崩溃() {
        // 回归：零参调用单参内建曾在 native 内越界 panic，现应在 invoke_builtin 拦截。
        // run_with_natives 仅注册英文原生名（中文别名由 CLI 的 register_builtins 装配）。
        let err = run_with_natives("len()").unwrap_err();
        assert!(err.message.contains("len"), "实际：{}", err.message);
        assert!(err.message.contains("参数"), "实际：{}", err.message);
        // 满足元数时正常执行
        assert_eq!(run_with_natives("len([1, 2, 3])").unwrap(), Object::Int(3));
    }

    #[test]
    fn 超深函数调用返回错误而非栈溢出() {
        // 回归：无限递归曾因 invoke_bytecode_function 嵌套 execute 撑爆原生栈。
        // 用有限但超过 MAX_FRAME_DEPTH 的递归，避免在到达守卫前撑爆测试线程小栈。
        let src = "函数 f(整数 n)\n\
                     如果 n 大于 50 那么 返回 n 结束\n\
                     返回 f(n 加 1)\n\
                   结束\nf(1)";
        let err = run_source(src).unwrap_err();
        assert!(
            err.message.contains("调用嵌套超过最大深度"),
            "实际：{}",
            err.message
        );
    }

    #[test]
    fn 递归调用返回值正确传递() {
        // 回归：操作数栈曾在函数帧间共享、无帧基址隔离，递归内层的临时压栈污染
        // 外层栈布局，导致「常量 加 递归结果」恒为 0（如 倒数(3) 返回 0）。
        // 修复：Frame 记录 stack_base，返回时截断回基址再压返回值；并为 if 假分支补 Pop。
        let src = "函数 倒数(整数 n) -> 整数\n\
                      如果 n 小于等于 0 那么 返回 0 结束\n\
                      返回 1 加 倒数(n 减 1)\n\
                    结束\n倒数(10)";
        assert_eq!(run_source(src).unwrap(), Object::Int(10));
    }

    #[test]
    fn 累加递归与双递归结果正确() {
        // 累加型递归（结果参与加法）与双递归（同帧两次调用）共同压测帧栈隔离。
        let sum = "函数 求和(整数 n) -> 整数\n\
                       如果 n 小于等于 1 那么 返回 1 结束\n\
                       返回 n 加 求和(n 减 1)\n\
                     结束\n求和(30)";
        assert_eq!(run_source(sum).unwrap(), Object::Int(465));

        let fib = "函数 斐波那契(整数 n) -> 整数\n\
                       如果 n 小于 2 那么 返回 n 结束\n\
                       返回 斐波那契(n 减 1) 加 斐波那契(n 减 2)\n\
                     结束\n斐波那契(10)";
        assert_eq!(run_source(fib).unwrap(), Object::Int(55));
    }

    #[test]
    fn 递归内层临时压栈不污染外层条件与运算() {
        // 回归：循环 + 条件 + 递归调用混合时，内层帧残留的操作数曾污染外层栈。
        // 用非递归的循环累计验证帧栈截断后条件布尔与后续运算栈布局仍正确。
        let src = "变量 累计 = 0\n\
                   遍历 [1, 2, 3] 中的 元素\n\
                       如果 元素 等于 2 那么 累计 = 累计 加 10 结束\n\
                       累计 = 累计 加 元素\n\
                   结束\n累计";
        assert_eq!(run_source(src).unwrap(), Object::Int(16));
    }

    #[test]
    fn 原生模型实例经字节码直通探针并往返() {
        // VM 端到端：带原生契约的模型实例经 CallNative 直入 fan-native 探针，
        // 宿主 derive 解码再编码回实例；契约键（含字段别名）在字节码往返后仍有效。
        let src = "定义 原生(\"codec.echoUser\") 函数 回声用户(任意 入参)\n 返回 空\n结束\n\
                   定义 原生(\"codec.user\") 模型 用户\n\
                     原生(\"name\") 属性 字符串 姓名\n\
                     属性 整数 年龄\n\
                   结束\n\
                   变量 某人 = 用户{姓名: \"凡\", 年龄: 3}\n\
                   变量 回来的 = 回声用户(某人)\n\
                   [回来的.姓名, 回来的.年龄]\n";
        assert_eq!(
            run_with_natives(src).unwrap(),
            Object::array(vec![Object::string("凡"), Object::Int(3)])
        );

        // echoList：数组/集合字段契约。
        let src2 = "定义 原生(\"codec.echoList\") 函数 回声组(任意 入参)\n 返回 空\n结束\n\
                    定义 原生(\"codec.team\") 模型 团队\n\
                      原生(\"name\") 属性 字符串 名称\n\
                      原生(\"成员\") 属性 成员\n\
                    结束\n\
                    变量 组 = 团队{名称: \"甲\", 成员: [1, 2, 3]}\n\
                    回声组(组).成员\n";
        assert_eq!(
            run_with_natives(src2).unwrap(),
            Object::array(vec![Object::Int(1), Object::Int(2), Object::Int(3)])
        );
    }

    #[test]
    fn 分段函数按参数类型重载() {
        // 同一拼接全名、仅参数类型不同的两个重载，VM 必须按运行时类型分派。
        let src = "函数 修改(字符串 值)的状态为(字符串 状态) -> 字符串\n\
                      返回 \"字符串\"\n\
                  结束\n\
                  函数 修改(整数 值)的状态为(字符串 状态) -> 字符串\n\
                      返回 \"整数\"\n\
                  结束\n\
                  修改(\"x\")的状态为(\"a\")";
        assert_eq!(
            run_source(src).unwrap(),
            Object::Str("字符串".to_string().into())
        );
        let src2 = "函数 修改(字符串 值)的状态为(字符串 状态) -> 字符串\n\
                       返回 \"字符串\"\n\
                   结束\n\
                   函数 修改(整数 值)的状态为(字符串 状态) -> 字符串\n\
                       返回 \"整数\"\n\
                   结束\n\
                   修改(1)的状态为(\"a\")";
        assert_eq!(
            run_source(src2).unwrap(),
            Object::Str("整数".to_string().into())
        );
    }

    #[test]
    fn 同根名分段重载按段名稳定分派() {
        // 同根名、段结构一致、仅末段名不同的重载，VM 必须各走各的实现。
        let src = "函数 在(整数 时间戳)上加秒(整数 秒数) -> 整数\n\
                      返回 时间戳 加 秒数\n\
                  结束\n\
                  函数 在(整数 时间戳)上加分钟(整数 分钟数) -> 整数\n\
                      返回 时间戳 加 分钟数 乘 60\n\
                  结束\n\
                  在(1000000)上加秒(5)";
        assert_eq!(run_source(src).unwrap(), Object::Int(1_000_005));
        let src2 = "函数 在(整数 时间戳)上加秒(整数 秒数) -> 整数\n\
                       返回 时间戳 加 秒数\n\
                   结束\n\
                   函数 在(整数 时间戳)上加分钟(整数 分钟数) -> 整数\n\
                       返回 时间戳 加 分钟数 乘 60\n\
                   结束\n\
                   在(1000000)上加分钟(1)";
        assert_eq!(run_source(src2).unwrap(), Object::Int(1_000_060));
    }

    #[test]
    fn 三段式空末段分段调用正确分派() {
        let src = "函数 拆分文本(字符串 文本)按(字符串 分隔符)成数组() -> 字符串\n\
                      返回 文本 加 分隔符\n\
                  结束\n\
                  拆分文本(\"a,b\")按(\",\")成数组()";
        assert_eq!(
            run_source(src).unwrap(),
            Object::Str("a,b,".to_string().into())
        );
    }

    #[test]
    fn 字符串与字符相加按拼接处理() {
        // 回归：VM 的 add 原本只支持 字符串+字符串，遇到 char 原生产出的字符类型
        // 会报「无法对 字符串 与 字符 执行加法」，与 tree/Go 分歧。
        let src = "定义 原生(\"char\") 函数 取字符(整数 编码) -> 字符\n\
                       返回 空\n\
                   结束\n\
                   变量 文本 = \"\"\n\
                   文本 = 文本 加 取字符(65)\n\
                   文本 = 取字符(66) 加 文本\n\
                   文本";
        assert_eq!(
            run_with_natives(src).unwrap(),
            Object::Str("BA".to_string().into())
        );
    }

    #[test]
    fn 分段函数可引用同模块兄弟顶层名() {
        // 回归：分段函数体引用同模块兄弟函数时，编译器把兄弟名描述为指向模块
        // 入口帧的 upvalue；MixfixCall 原先传空 upvalue，导致 LoadUpvalue 越界。
        let src = "函数 助手(整数 基数) -> 整数\n\
                       返回 基数 乘 10\n\
                   结束\n\
                   函数 在(整数 基数)上加(整数 增量) -> 整数\n\
                       返回 助手(基数) 加 增量\n\
                   结束\n\
                   在(5)上加(3)";
        assert_eq!(run_source(src).unwrap(), Object::Int(53));
    }

    #[test]
    fn 数组内建成员长度与反转() {
        match run_source("变量 组 = [1, 2, 3]\n[组.长度, 组.反转]").unwrap() {
            Object::Array(a) => {
                let got = a.0.borrow().clone();
                assert_eq!(got[0], Object::Int(3));
                match &got[1] {
                    Object::Array(rev) => assert_eq!(
                        *rev.0.borrow(),
                        vec![Object::Int(3), Object::Int(2), Object::Int(1)]
                    ),
                    other => panic!("期望反转数组，实际 {other:?}"),
                }
            }
            other => panic!("期望数组，实际 {other:?}"),
        }
        // 反转不改原数组。
        assert_eq!(
            run_source("变量 组 = [1, 2]\n组.反转\n组").unwrap(),
            Object::array(vec![Object::Int(1), Object::Int(2)])
        );
    }

    #[test]
    fn 字典内建成员长度键值且用户键优先() {
        let len = run_source("变量 表 = {\"甲\": 1, \"乙\": 2}\n表.长度").unwrap();
        assert_eq!(len, Object::Int(2));
        match run_source("变量 表 = {\"甲\": 1, \"乙\": 2}\n表.键").unwrap() {
            Object::Array(a) => assert_eq!(
                *a.0.borrow(),
                vec![Object::string("甲"), Object::string("乙")]
            ),
            other => panic!("期望键数组，实际 {other:?}"),
        }
        assert_eq!(
            run_source("变量 表 = {\"甲\": 1, \"乙\": 2}\n表.值").unwrap(),
            Object::array(vec![Object::Int(1), Object::Int(2)])
        );
        // 用户键优先于同名内建成员。
        assert_eq!(
            run_source("变量 表 = {\"长度\": 99}\n表.长度").unwrap(),
            Object::Int(99)
        );
        // 无此用户键时回退内建成员。
        assert_eq!(
            run_source("变量 表 = {\"甲\": 1}\n表.长度").unwrap(),
            Object::Int(1)
        );
    }

    /// 内存版模块加载器：把路径映射到源码，仿照 fan-cli 的 FsModuleLoader 在
    /// 主/子 VM 间共享运行时、闭包表、模块表、分段表与方法表，用于跨成员分派测试。
    struct MemoryLoader {
        sources: std::collections::HashMap<String, String>,
        runtime: Rc<RefCell<Runtime>>,
        registry: SharedRegistry,
        modules: SharedModules,
        mixfix: SharedMixfixRegistry,
        methods: SharedMethodTables,
        next_id: Rc<RefCell<ModuleId>>,
        /// 仅测试使用：子模块是否走 AST→HIR→字节码。
        use_hir: bool,
    }

    impl MemoryLoader {
        fn new(
            sources: std::collections::HashMap<String, String>,
            runtime: Rc<RefCell<Runtime>>,
            registry: SharedRegistry,
            modules: SharedModules,
            mixfix: SharedMixfixRegistry,
            methods: SharedMethodTables,
            use_hir: bool,
        ) -> Self {
            MemoryLoader {
                sources,
                runtime,
                registry,
                modules,
                mixfix,
                methods,
                next_id: Rc::new(RefCell::new(1)),
                use_hir,
            }
        }

        fn child(&self) -> Self {
            MemoryLoader {
                sources: self.sources.clone(),
                runtime: Rc::clone(&self.runtime),
                registry: Rc::clone(&self.registry),
                modules: Rc::clone(&self.modules),
                mixfix: Rc::clone(&self.mixfix),
                methods: Rc::clone(&self.methods),
                next_id: Rc::clone(&self.next_id),
                use_hir: self.use_hir,
            }
        }
    }

    impl ModuleLoader for MemoryLoader {
        fn load(&mut self, path: &str) -> VmResult<Object> {
            let source = self
                .sources
                .get(path)
                .ok_or_else(|| VmError::new(format!("测试加载器找不到模块 {path}")))?;
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "子模块解析错误：{errors:?}");
            let chunk = if self.use_hir {
                let hir = fan_hir::lower_program(&program).expect("子模块 AST→HIR 应成功");
                fan_code::hir_lower::lower_hir(&hir).expect("子模块 HIR→字节码应成功")
            } else {
                compile_program(&program).expect("子模块编译应成功")
            };
            let id = {
                let mut next = self.next_id.borrow_mut();
                let id = *next;
                *next += 1;
                id
            };
            self.modules.borrow_mut().insert(id, Rc::new(chunk.clone()));
            let exports = chunk.exports.clone();
            let top_slots = chunk.top_slots.clone();

            let mut vm = Vm::new_unlinked(id, &chunk, Rc::clone(&self.runtime))
                .with_shared_registry(Rc::clone(&self.registry))
                .with_shared_modules(Rc::clone(&self.modules))
                .with_shared_mixfix_registry(Rc::clone(&self.mixfix))
                .with_shared_method_tables(Rc::clone(&self.methods))
                .with_loader(Box::new(self.child()));
            vm.link_module(id, &chunk);
            let base = vm.slots_len();
            vm.run_module(id)?;

            let mut module = fan_object::ModuleValue::new(path);
            for export in &exports {
                if let Some((_, slot)) = top_slots.iter().find(|(n, _)| n == export) {
                    let value = vm.entry_slot(base, *slot);
                    module.set(export.clone(), value);
                }
            }
            Ok(Object::Module(Rc::new(RefCell::new(module))))
        }
    }

    /// 用内存加载器跑「主模块 + 若干子模块源码」，返回主模块入口结果。
    fn run_with_modules(
        main: &str,
        sources: std::collections::HashMap<String, String>,
    ) -> Result<Object, VmError> {
        run_with_modules_mode(main, sources, false)
    }

    /// 可选 HIR 编译路径的内存模块执行入口；仅供 HIR 对拍测试使用。
    fn run_with_modules_mode(
        main: &str,
        sources: std::collections::HashMap<String, String>,
        use_hir: bool,
    ) -> Result<Object, VmError> {
        let (program, errors) = parse_program(main);
        assert!(errors.is_empty(), "主模块解析错误：{errors:?}");
        let module = if use_hir {
            let hir = fan_hir::lower_program(&program).expect("主模块 AST→HIR 应成功");
            fan_code::hir_lower::lower_hir(&hir).expect("主模块 HIR→字节码应成功")
        } else {
            compile_program(&program).expect("主模块编译应成功")
        };
        let runtime = Rc::new(RefCell::new(Runtime::new()));
        fan_native::register_natives(&mut runtime.borrow_mut());
        let vm = Vm::new_unlinked(MAIN_MODULE, &module, runtime.clone());
        let registry = vm.shared_registry();
        let modules = vm.shared_modules();
        let mixfix = vm.shared_mixfix_registry();
        let methods = vm.shared_method_tables();
        let loader = MemoryLoader::new(
            sources,
            runtime,
            Rc::clone(&registry),
            Rc::clone(&modules),
            Rc::clone(&mixfix),
            Rc::clone(&methods),
            use_hir,
        );
        let mut vm = vm
            .with_shared_registry(registry)
            .with_shared_modules(modules)
            .with_shared_mixfix_registry(mixfix)
            .with_shared_method_tables(methods)
            .with_loader(Box::new(loader));
        vm.link_main_module();
        vm.run()
    }

    #[test]
    fn 跨模块基本类型扩展方法可解析且捕获upvalue() {
        let mut sources = std::collections::HashMap::new();
        sources.insert(
            "字符串扩展".to_string(),
            "变量 前缀 = \"前缀:\"\n\
             定义 字符串 的 方法 加盖() -> 字符串\n 返回 前缀 加 自己\n结束\n\
             公开 函数 占位() -> 整数\n 返回 1\n结束\n"
                .to_string(),
        );
        let main = "导入 \"字符串扩展\" 作为 扩\n\"abc\".加盖()";
        assert_eq!(
            run_with_modules(main, sources).unwrap(),
            Object::string("前缀:abc")
        );
    }

    #[test]
    fn 跨模块命名类型扩展方法可解析() {
        let mut sources = std::collections::HashMap::new();
        sources.insert(
            "命名扩展".to_string(),
            "定义 类型 标识 为 整数\n\
             定义 标识 的 方法 翻倍() -> 整数\n 返回 自己 乘 2\n结束\n\
             公开 函数 造(整数 x) -> 标识\n 返回 标识(x)\n结束\n"
                .to_string(),
        );
        let main = "导入 \"命名扩展\" 作为 扩\n变量 标 = 扩.造(21)\n标.翻倍()";
        assert_eq!(run_with_modules(main, sources).unwrap(), Object::Int(42));
    }

    /// 同一主/子模块源码分别走 AST 与 HIR 编译，在独立 VM 和模块表中执行并比较。
    fn run_hir_modules_execution_parity(
        main: &str,
        sources: std::collections::HashMap<String, String>,
    ) -> Result<Object, VmError> {
        let ast_result = run_with_modules_mode(main, sources.clone(), false);
        let hir_result = run_with_modules_mode(main, sources, true);
        match (ast_result, hir_result) {
            (Ok(ast), Ok(hir)) => {
                assert_eq!(ast, hir, "AST/HIR 跨模块返回对象不一致");
                Ok(ast)
            }
            (Err(ast), Err(hir)) => {
                assert_eq!(ast.message, hir.message, "AST/HIR 跨模块错误消息不一致");
                assert_eq!(ast.code, hir.code, "AST/HIR 跨模块错误码不一致");
                Err(ast)
            }
            (ast, hir) => panic!("AST/HIR 跨模块执行成功状态不一致：AST={ast:?}, HIR={hir:?}"),
        }
    }

    #[test]
    fn hir成员模型composite跨模块执行对拍() {
        let mut sources = std::collections::HashMap::new();
        sources.insert(
            "图形".to_string(),
            "公开 定义 模型 矩形\n\
             公开 属性 整数 宽\n\
             公开 属性 整数 高\n\
             结束\n"
                .to_string(),
        );
        let main = "导入 \"图形\" 作为 图形\n\
                    变量 r = 图形.矩形{宽: 3, 高: 4}\n\
                    [r.宽, r.高, 图形.矩形{宽: 5, 高: 6}.宽]";
        let result = run_hir_modules_execution_parity(main, sources).unwrap();
        assert_eq!(
            result,
            Object::array(vec![Object::Int(3), Object::Int(4), Object::Int(5)])
        );
    }

    #[test]
    fn hir成员composite按源码字段顺序求值() {
        let main = "变量 日志 = \"\"\n\
                    模型 坐标\n\
                        公开 属性 整数 横向\n\
                        公开 属性 整数 纵向\n\
                    结束\n\
                    模型 模型盒\n\
                        属性 任意 类型值\n\
                    结束\n\
                    变量 盒 = 模型盒()\n\
                    盒.类型值 = 坐标\n\
                    函数 记录(字符串 名字, 整数 数值) -> 整数\n\
                        日志 = 日志 加 名字\n\
                        返回 数值\n\
                    结束\n\
                    变量 p = 盒.类型值{横向: 记录(\"横向\", 3), 纵向: 记录(\"纵向\", 4)}\n\
                    日志";
        let result =
            run_hir_modules_execution_parity(main, std::collections::HashMap::new()).unwrap();
        assert_eq!(result, Object::string("横向纵向"));
    }

    #[test]
    fn hir成员composite的非模型成员在运行期明确失败() {
        let main = "模型 模型盒\n\
                        属性 任意 类型值\n\
                    结束\n\
                    变量 盒 = 模型盒()\n\
                    盒.类型值{横向: 3}";
        let error = run_hir_modules_execution_parity(main, std::collections::HashMap::new())
            .expect_err("空成员不是模型，应在 GetMember 后明确失败");
        assert!(error.message.contains("复合字面量目标不是模型"));
    }

    #[test]
    fn 绑定分析不改变字节码与跨模块闭包执行() {
        let main = "导入 \"图形\" 作为 图形\n\
                    变量 基数 = 2\n\
                    函数 计算(整数 x)\n\
                        变量 r = 图形.矩形{宽: x, 高: 基数}\n\
                        变量 f = (整数 y) => r.宽 加 y 加 基数\n\
                        返回 f(3)\n\
                    结束\n\
                    计算(5)";
        let (program, errors) = parse_program(main);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = fan_hir::lower_program(&program).expect("HIR 应降级成功");
        let before = fan_code::hir_lower::lower_hir(&hir).expect("分析前编译应成功");
        let analysis =
            fan_hir::analyze_bindings(&hir, fan_hir::AnalysisModuleId(0)).expect("绑定分析应成功");
        assert!(analysis.declarations.iter().any(|d| d.name == "基数"));
        assert!(analysis
            .references
            .iter()
            .any(|r| matches!(r.resolution, fan_hir::Resolution::DynamicMember { .. })));
        let after = fan_code::hir_lower::lower_hir(&hir).expect("分析后编译应成功");
        assert_eq!(before, after, "纯分析不得改变 ModuleChunk");

        let mut sources = std::collections::HashMap::new();
        sources.insert(
            "图形".to_string(),
            "公开 定义 模型 矩形\n\
             公开 属性 整数 宽\n\
             公开 属性 整数 高\n\
             结束\n"
                .to_string(),
        );
        let result = run_hir_modules_execution_parity(main, sources).unwrap();
        assert_eq!(result, Object::Int(10));
    }

    #[test]
    fn hir_through跨模块值普通调用嵌套与分段执行对拍() {
        let mut sources = std::collections::HashMap::new();
        sources.insert(
            "工具".to_string(),
            "公开 变量 答案 = 21\n\
             公开 函数 加倍(整数 数) -> 整数\n\
             \t返回 数 乘 2\n\
             结束\n\
             公开 函数 求(数组 数列)的最大值() -> 整数\n\
             \t变量 结果 = 数列[0]\n\
             \t遍历 数列 中的 值\n\
             \t\t如果 值 > 结果 那么\n\
             \t\t\t结果 = 值\n\
             \t\t结束\n\
             \t结束\n\
             \t返回 结果\n\
             结束\n"
                .to_string(),
        );
        sources.insert("备选".to_string(), "公开 变量 答案 = 20\n".to_string());
        let main = "\
导入 \"工具\" 作为 工具
导入 \"备选\" 作为 备选
变量 模块值 = 通过 工具 答案
变量 普通调用 = 通过 工具 加倍(3)
变量 嵌套调用 = 通过 工具 加倍(通过 备选 答案)
变量 分段调用 = 通过 工具 求([7, 1, 4])的最大值()
[模块值, 普通调用, 嵌套调用, 分段调用]
";
        assert_eq!(
            run_hir_modules_execution_parity(main, sources).unwrap(),
            Object::array(vec![
                Object::Int(21),
                Object::Int(6),
                Object::Int(40),
                Object::Int(7),
            ])
        );
    }

    #[test]
    fn hir_member分段跨模块与三段调用执行对拍() {
        let mut sources = std::collections::HashMap::new();
        sources.insert(
            "工具".to_string(),
            "公开 函数 求(数组 数列)的最大值() -> 整数\n\
             \t变量 结果 = 数列[0]\n\
             \t遍历 数列 中的 值\n\
             \t\t如果 值 > 结果 那么\n\
             \t\t\t结果 = 值\n\
             \t\t结束\n\
             \t结束\n\
             \t返回 结果\n\
             结束\n\
             公开 函数 计算(整数 甲)加上(整数 乙)再乘(整数 丙) -> 整数\n\
             \t返回 (甲 + 乙) * 丙\n\
             结束\n"
                .to_string(),
        );
        let main = "\
导入 \"工具\" 作为 工具
变量 最大值 = 工具.求([3, 9, 2])的最大值()
变量 计算值 = 工具.计算(1)加上(2)再乘(3)
[最大值, 计算值]
";
        assert_eq!(
            run_hir_modules_execution_parity(main, sources).unwrap(),
            Object::array(vec![Object::Int(9), Object::Int(9)])
        );
    }

    #[test]
    fn 崩溃恢复后规范错误携带非空调用栈() {
        // 回归：VM 调用字节码函数时未向 Runtime 压函数帧，导致 崩溃了 的错误
        // 调用栈恒为空，与树遍历求值器不一致。
        let src = "变量 恢复到 = 空\n\
                   函数 执行()\n\
                   稍后 函数()\n 恢复到 = 恢复()\n 结束\n\
                   崩溃了(\"磁盘满\")\n结束\n\
                   执行()\n 恢复到.调用栈";
        match run_source(src).unwrap() {
            Object::Array(frames) => assert!(!frames.0.borrow().is_empty(), "调用栈不应为空"),
            other => panic!("期望调用栈数组，实际 {other:?}"),
        }
    }

    // ===== 协程并发（阶段 A：单线程协作式 fiber + 管道）=====

    /// 并发原语的凡语声明前缀：go* 契约由 VM 直接拦截，无需在 Runtime 注册。
    const 并发原语前缀: &str = "\
定义 原生(\"goChanNew\") 函数 创建管道(任意 容量)\n 返回 空\n结束\n\
定义 原生(\"goChanSend\") 函数 发送(任意 管, 任意 值)\n 返回 空\n结束\n\
定义 原生(\"goChanRecv\") 函数 读取(任意 管)\n 返回 空\n结束\n\
定义 原生(\"goChanClose\") 函数 关闭(任意 管)\n 返回 空\n结束\n\
定义 原生(\"goTaskWait\") 函数 等待(任意 任务)\n 返回 空\n结束\n\
定义 原生(\"goTaskWaitAll\") 函数 等待全部(任意 任务组)\n 返回 空\n结束\n\
 定义 原生(\"goSelect\") 函数 选择原生(任意 分支, 任意 有否则)\n 返回 空\n结束\n";

    #[test]
    fn 协程派生并等待取返回值() {
        let src = format!(
            "{并发原语前缀}\n\
             函数 打招呼(任意 名)\n 返回 42\n结束\n\
             变量 任务甲 = 启动 打招呼(\"凡\")\n\
             等待(任务甲)"
        );
        assert_eq!(run_source(&src).unwrap(), Object::Int(42));
    }

    #[test]
    fn 有缓冲管道单fiber多轮收发() {
        let src = format!(
            "{并发原语前缀}\n\
             函数 工人(任意 管)\n\
             遍历 [0, 1, 2] 中的 n\n 变量 值, ok = 读取(管)\n 结束\n\
             返回 \"done\"\n结束\n\
             变量 管 = 创建管道(3)\n\
             变量 任务甲 = 启动 工人(管)\n\
             发送(管, 10)\n发送(管, 20)\n发送(管, 30)\n\
             等待(任务甲)"
        );
        assert_eq!(run_source(&src).unwrap(), Object::Str("done".into()));
    }

    #[test]
    fn 无缓冲双协程循环内多轮握手() {
        // 决策门 3.2：两个派生 fiber 在遍历循环内多轮 ping-pong，验证多次挂起/恢复。
        let src = format!(
            "{并发原语前缀}\n\
             函数 工人(任意 管)\n\
             遍历 [0, 1, 2] 中的 n\n\
               变量 值, ok = 读取(管)\n\
               发送(管, 值 加 100)\n\
             结束\n 返回 \"w\"\n结束\n\
             函数 主导(任意 管)\n\
             变量 收到 = 0\n\
             遍历 [0, 1, 2] 中的 n\n\
               发送(管, n)\n\
               变量 回应, ok = 读取(管)\n\
               收到 = 回应\n\
             结束\n 返回 收到\n结束\n\
             变量 管 = 创建管道(0)\n\
             变量 工人任务 = 启动 工人(管)\n\
             变量 主导任务 = 启动 主导(管)\n\
             变量 主导结果 = 等待(主导任务)\n\
             等待(工人任务)\n\
             主导结果"
        );
        assert_eq!(run_source(&src).unwrap(), Object::Int(102));
    }

    #[test]
    fn 失败任务在等待处传播错误() {
        let src = format!(
            "{并发原语前缀}\n\
             函数 坏工人(任意 名)\n 崩溃了(\"故意失败\")\n结束\n\
             变量 任务甲 = 启动 坏工人(\"凡\")\n\
             等待(任务甲)"
        );
        let err = run_source(&src).expect_err("未恢复的协程错误应在等待处传播");
        assert!(err.message.contains("故意失败"), "实际：{}", err.message);
    }

    #[test]
    fn 全员阻塞报死锁规范错误() {
        // 主 fiber 向无缓冲管道发送且无任何读取方 → 就绪空、等待非空。
        let src = format!(
            "{并发原语前缀}\n\
             变量 管 = 创建管道(0)\n发送(管, 1)"
        );
        let err = run_source(&src).expect_err("应检测到死锁");
        assert!(
            err.message.contains("所有协程均阻塞"),
            "实际：{}",
            err.message
        );
    }

    #[test]
    fn 向已关闭管道发送可恢复且带错误码() {
        let src = format!(
            "{并发原语前缀}\n\
             变量 拿到 = 空\n\
             函数 试发送(任意 管)\n\
               稍后 函数()\n 拿到 = 恢复()\n 结束\n\
               发送(管, 1)\n\
             结束\n\
             变量 管 = 创建管道(1)\n关闭(管)\n试发送(管)\n拿到.错误码"
        );
        assert_eq!(run_source(&src).unwrap(), Object::string("CHANNEL_CLOSED"));
    }

    #[test]
    fn 重复关闭可恢复且带错误码() {
        let src = format!(
            "{并发原语前缀}\n\
             变量 拿到 = 空\n\
             函数 试关闭(任意 管)\n\
               稍后 函数()\n 拿到 = 恢复()\n 结束\n\
               关闭(管)\n\
             结束\n\
             变量 管 = 创建管道(1)\n关闭(管)\n试关闭(管)\n拿到.错误码"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::string("CHANNEL_DOUBLE_CLOSE")
        );
    }

    #[test]
    fn 死锁可恢复且带错误码() {
        let src = format!(
            "{并发原语前缀}\n\
             变量 拿到 = 空\n\
             函数 试发送(任意 管)\n\
               稍后 函数()\n 拿到 = 恢复()\n 结束\n\
               发送(管, 1)\n\
             结束\n\
             变量 管 = 创建管道(0)\n试发送(管)\n拿到.错误码"
        );
        assert_eq!(run_source(&src).unwrap(), Object::string("DEADLOCK"));
    }

    #[test]
    fn 可恢复原生错误未被恢复时仍中止到顶层() {
        // 无 稍后/恢复 接管：可恢复错误按未恢复崩溃上抛，而非被静默吞掉。
        let src = format!(
            "{并发原语前缀}\n\
             变量 管 = 创建管道(1)\n关闭(管)\n发送(管, 1)"
        );
        let err = run_source(&src).expect_err("未恢复的可恢复错误应中止");
        assert!(
            err.message.contains("未恢复的崩溃"),
            "实际：{}",
            err.message
        );
        assert_eq!(err.code.as_deref(), Some("CHANNEL_CLOSED"));
    }

    #[test]
    fn 关闭管道读取耗尽后返回关闭二元组() {
        let src = format!(
            "{并发原语前缀}\n\
             变量 管 = 创建管道(1)\n发送(管, 7)\n关闭(管)\n\
             变量 首个, ok1 = 读取(管)\n\
             变量 零值, ok2 = 读取(管)\n\
             [首个, ok1, ok2]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![
                Object::Int(7),
                Object::Bool(true),
                Object::Bool(false)
            ])
        );
    }

    #[test]
    fn 协程内稍后恢复与闭包upvalue隔离() {
        // 两个 fiber 各持独立闭包计数（open upvalue），崩溃经 稍后/恢复 捕获，互不串扰。
        let src = format!(
            "{并发原语前缀}\n\
             函数 造计数(任意 起点)\n\
               变量 计数 = 起点\n\
               函数 递增(任意 管)\n\
                 变量 已恢复 = 空\n\
                 函数 内部()\n\
                   稍后 函数()\n 已恢复 = 恢复()\n 结束\n\
                   崩溃了(\"x\")\n\
                 结束\n\
                 内部()\n\
                 计数 = 计数 加 1\n发送(管, 计数)\n\
               结束\n\
               返回 递增\n\
             结束\n\
             变量 管 = 创建管道(0)\n\
             变量 甲 = 造计数(0)\n变量 乙 = 造计数(100)\n\
             变量 t1 = 启动 甲(管)\n变量 t2 = 启动 乙(管)\n\
             变量 a, oa = 读取(管)\n变量 b, ob = 读取(管)\n\
             等待(t1)\n等待(t2)\n\
             [a, b]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![Object::Int(1), Object::Int(101)])
        );
    }

    #[test]
    fn 等待全部汇聚多任务且按句柄顺序() {
        // 三个任务各从无缓冲管道读一个值再加工。管道读取按 FIFO：先发送的值被最先调度
        // 运行的任务取走；但无论每个任务拿到哪个值，等待全部 的结果都严格按句柄声明顺序
        // （t1、t2、t3）汇聚，而不是按任务完成先后。
        let src = format!(
            "{并发原语前缀}\n\
             函数 加工(任意 管, 任意 基数)\n\
               变量 v, ok = 读取(管)\n 返回 v 加 基数\n结束\n\
             变量 管 = 创建管道(0)\n\
             变量 t1 = 启动 加工(管, 1000)\n\
             变量 t2 = 启动 加工(管, 2000)\n\
             变量 t3 = 启动 加工(管, 3000)\n\
             发送(管, 3)\n发送(管, 2)\n发送(管, 1)\n\
             等待全部([t1, t2, t3])"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![
                Object::Int(1003),
                Object::Int(2002),
                Object::Int(3001)
            ])
        );
    }

    #[test]
    fn 等待全部空组与单任务边界() {
        let src = format!(
            "{并发原语前缀}\n\
             函数 答()\n 返回 7\n结束\n\
             变量 空组 = 等待全部([])\n\
             变量 单组 = 等待全部([启动 答()])\n\
             [空组, 单组]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![
                Object::array(vec![]),
                Object::array(vec![Object::Int(7)])
            ])
        );
    }

    #[test]
    fn 等待全部遇失败任务传播首个错误() {
        // 结构化保证：组内任一任务未恢复的错误在等待全部处冒泡，不静默吞错。
        let src = format!(
            "{并发原语前缀}\n\
             函数 好的()\n 返回 1\n结束\n\
             函数 坏的()\n 崩溃了(\"组内失败\")\n结束\n\
             等待全部([启动 好的(), 启动 坏的()])"
        );
        let err = run_source(&src).expect_err("失败任务的错误应在等待全部处传播");
        assert!(err.message.contains("组内失败"), "实际：{}", err.message);
    }

    #[test]
    fn 连续两次等待全部不泄漏栈状态() {
        // 回归：任务组等待采用重入续体（不做值栈交付），连续两次调用各自独立汇聚，
        // 不复用上次的任务列表、也不在值栈残留交付值。
        let src = format!(
            "{并发原语前缀}\n\
             函数 甲()\n 返回 1\n结束\n\
             函数 乙()\n 返回 2\n结束\n\
             变量 r1 = 等待全部([启动 甲()])\n\
             变量 r2 = 等待全部([启动 乙()])\n\
             [r1, r2]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![
                Object::array(vec![Object::Int(1)]),
                Object::array(vec![Object::Int(2)])
            ])
        );
    }

    #[test]
    fn 等待全部多轮挂起唤醒后仍正确汇聚() {
        // 回归：任务组分多次挂起/信号唤醒（重入），最终全部终结才返回且无残留 fiber。
        let src = format!(
            "{并发原语前缀}\n\
             函数 平方(任意 管)\n\
               变量 v, ok = 读取(管)\n 返回 v 乘 v\n结束\n\
             变量 管 = 创建管道(0)\n\
             变量 任务组 = [启动 平方(管), 启动 平方(管), 启动 平方(管), 启动 平方(管)]\n\
             发送(管, 1)\n发送(管, 2)\n发送(管, 3)\n发送(管, 4)\n\
             等待全部(任务组)"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![
                Object::Int(1),
                Object::Int(4),
                Object::Int(9),
                Object::Int(16)
            ])
        );
    }

    #[test]
    fn 选择多就绪按声明序选第一个() {
        // 确定性：两个管道都有值时，恒选源码中靠前的分支，多次运行一致。
        let src = format!(
            "{并发原语前缀}\n\
             变量 a = 创建管道(1)\n 变量 b = 创建管道(1)\n\
             发送(a, \"甲\")\n 发送(b, \"乙\")\n\
             变量 序号, 值, ok = 选择原生([\
               {{\"op\": \"recv\", \"chan\": a}}, \
               {{\"op\": \"recv\", \"chan\": b}}\
             ], 假)\n\
             [序号, 值, ok]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![
                Object::Int(0),
                Object::Str("甲".into()),
                Object::Bool(true)
            ])
        );
    }

    #[test]
    fn 选择否则分支非阻塞不挂起() {
        // 所有分支不可操作且提供否则：立即返回 (-1, 空, 假)，fiber 不挂起。
        let src = format!(
            "{并发原语前缀}\n\
             变量 c = 创建管道(1)\n\
             变量 序号, 值, ok = 选择原生([\
               {{\"op\": \"recv\", \"chan\": c}}\
             ], 真)\n\
             [序号, ok]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![Object::Int(-1), Object::Bool(false)])
        );
    }

    #[test]
    fn 选择挂起后被另一协程唤醒命中并交付() {
        // 无否则、分支暂不可操作 → 多路登记挂起；生产者发送后信号唤醒，重入提交读取结果。
        let src = format!(
            "{并发原语前缀}\n\
             函数 生产者(任意 管)\n 发送(管, \"迟到的值\")\n结束\n\
             变量 d = 创建管道(0)\n\
             变量 t = 启动 生产者(d)\n\
             变量 序号, 值, ok = 选择原生([\
               {{\"op\": \"recv\", \"chan\": d}}\
             ], 假)\n\
             等待(t)\n\
             [序号, 值, ok]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![
                Object::Int(0),
                Object::Str("迟到的值".into()),
                Object::Bool(true)
            ])
        );
    }

    #[test]
    fn 选择多路挂起命中先就绪的非首分支() {
        // 两个无缓冲读取分支都挂起，第二个通道先被满足 → 唤醒记录分支 1，重入不重扫。
        let src = format!(
            "{并发原语前缀}\n\
             函数 晚生产者(任意 管)\n 发送(管, 99)\n结束\n\
             变量 f = 创建管道(0)\n 变量 g = 创建管道(0)\n\
             变量 t = 启动 晚生产者(g)\n\
             变量 序号, 值, ok = 选择原生([\
               {{\"op\": \"recv\", \"chan\": f}}, \
               {{\"op\": \"recv\", \"chan\": g}}\
             ], 假)\n\
             等待(t)\n\
             [序号, 值]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![Object::Int(1), Object::Int(99)])
        );
    }

    #[test]
    fn 选择发送分支就绪立即入队() {
        // 有缓冲未满的发送分支立即可操作：命中序号 0，随后可从管道回读该值。
        let src = format!(
            "{并发原语前缀}\n\
             变量 e = 创建管道(1)\n\
             变量 序号, 值, ok = 选择原生([\
               {{\"op\": \"send\", \"chan\": e, \"value\": \"发出\"}}\
             ], 假)\n\
             变量 回读, rok = 读取(e)\n\
             [序号, ok, 回读]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![
                Object::Int(0),
                Object::Bool(true),
                Object::Str("发出".into())
            ])
        );
    }

    #[test]
    fn 选择挂起等待时管道关闭返回关闭态() {
        // select 读取挂起期间管道被关闭：唤醒走关闭分支，返回 (序号, 空, 假) 而非死锁。
        let src = format!(
            "{并发原语前缀}\n\
             函数 延迟关闭(任意 管)\n 关闭(管)\n结束\n\
             变量 h = 创建管道(0)\n\
             变量 t = 启动 延迟关闭(h)\n\
             变量 序号, 值, ok = 选择原生([\
               {{\"op\": \"recv\", \"chan\": h}}\
             ], 假)\n\
             等待(t)\n\
             [序号, ok]"
        );
        assert_eq!(
            run_source(&src).unwrap(),
            Object::array(vec![Object::Int(0), Object::Bool(false)])
        );
    }

    #[test]
    fn 选择无否则全阻塞报死锁规范错误() {
        // 无否则、所有分支永久不可操作 → 既有死锁检测捕获，报规范错误而非静默挂起。
        let src = format!(
            "{并发原语前缀}\n\
             变量 a = 创建管道(0)\n 变量 b = 创建管道(1)\n\
             选择原生([\
               {{\"op\": \"recv\", \"chan\": a}}, \
               {{\"op\": \"recv\", \"chan\": b}}\
             ], 假)"
        );
        let err = run_source(&src).expect_err("全部分支阻塞应触发死锁检测");
        assert!(
            err.message.contains("所有协程均阻塞"),
            "实际：{}",
            err.message
        );
    }

    /// 同一源码分别走 AST 直降与 HIR 并行降级，由两个全新 VM 执行并比较结果。
    /// 错误只比较稳定 message/code；HIR 尚无源码行号，不比较 offset/line。
    fn run_hir_execution_parity(source: &str) -> Result<Object, VmError> {
        run_hir_execution_parity_inner(source, false)
    }

    /// 与 [`run_hir_execution_parity`] 相同，但为两个 VM 注册同一组原生函数。
    fn run_hir_native_execution_parity(source: &str) -> Result<Object, VmError> {
        run_hir_execution_parity_inner(source, true)
    }

    fn run_hir_execution_parity_inner(
        source: &str,
        register_natives: bool,
    ) -> Result<Object, VmError> {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "测试源码不应有解析错误：{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let hir = fan_hir::lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = fan_code::hir_lower::lower_hir(&hir).expect("HIR→字节码应成功");

        let run = |chunk: &fan_code::ModuleChunk| {
            let runtime = Rc::new(RefCell::new(Runtime::new()));
            if register_natives {
                fan_native::register_natives(&mut runtime.borrow_mut());
            }
            let mut vm = Vm::new(chunk, runtime);
            vm.run()
        };
        let ast_result = run(&ast_chunk);
        let hir_result = run(&hir_chunk);
        match (ast_result, hir_result) {
            (Ok(ast), Ok(hir)) => {
                assert_eq!(ast, hir, "AST/HIR VM 返回对象不一致");
                Ok(ast)
            }
            (Err(ast), Err(hir)) => {
                assert_eq!(ast.message, hir.message, "AST/HIR 运行错误消息不一致");
                assert_eq!(ast.code, hir.code, "AST/HIR 运行错误码不一致");
                Err(ast)
            }
            (ast, hir) => panic!("AST/HIR 执行成功状态不一致：AST={ast:?}, HIR={hir:?}"),
        }
    }

    #[test]
    fn hir普通模型字段写入与读取执行对拍() {
        let source = "\
模型 坐标
    公开 属性 整数 横向
    公开 属性 整数 纵向
结束
定义 函数 写入并求和(任意 物)
    物.纵向 = 5
    返回 物.横向 加 物.纵向
结束
变量 p = 坐标{横向: 3, 纵向: 4}
变量 结果 = 写入并求和(p)
结果
";
        assert_eq!(run_hir_execution_parity(source).unwrap(), Object::Int(8));
    }

    #[test]
    fn hir未提供字段保持空值执行对拍() {
        let source = "\
模型 坐标
    属性 整数 横向
    属性 整数 纵向
结束
变量 p = 坐标{横向: 9}
p.纵向
";
        assert_eq!(run_hir_execution_parity(source).unwrap(), Object::Nil);
    }

    #[test]
    fn hir嵌套composite字段链执行对拍() {
        let source = "\
模型 坐标
    属性 整数 横向
结束
模型 线段
    属性 坐标 起点
    属性 坐标 终点
结束
变量 线 = 线段{起点: 坐标{横向: 1}, 终点: 坐标{横向: 6}}
线.终点.横向
";
        assert_eq!(run_hir_execution_parity(source).unwrap(), Object::Int(6));
    }

    #[test]
    fn hir无参构造不调用初始化且可读取执行对拍() {
        let source = "\
模型 坐标
    属性 整数 横向
结束
变量 p = 坐标()
p.横向
";
        assert_eq!(run_hir_execution_parity(source).unwrap(), Object::Nil);
    }

    #[test]
    fn hir方法读写字段与链式调用执行对拍() {
        let source = "\
模型 计数器
    公开 属性 整数 次数
结束
定义 计数器 的 方法 累加(整数 增量)
    自己.次数 = 自己.次数 加 增量
    返回 自己
结束
定义 计数器 的 方法 读取() -> 整数
    返回 自己.次数
结束
变量 c = 计数器{次数: 0}
c.累加(5).累加(7).读取()
";
        assert_eq!(run_hir_execution_parity(source).unwrap(), Object::Int(12));
    }

    #[test]
    fn hir带参构造经初始化写值执行对拍() {
        let source = "\
模型 点
    属性 整数 横
    属性 整数 纵
结束
定义 点 的 方法 初始化(任意 自己, 整数 横, 整数 纵)
    自己.横 = 横
    自己.纵 = 纵
结束
变量 p = 点(3, 4)
p.横 加 p.纵
";
        assert_eq!(run_hir_execution_parity(source).unwrap(), Object::Int(7));
    }

    #[test]
    fn hir无初始化构造传参错误双路径一致() {
        let source = "\
模型 空盒
结束
空盒(1)
";
        let err = run_hir_execution_parity(source).expect_err("无初始化却传参应报错");
        assert!(
            err.message.contains("没有 初始化 方法，不应传参"),
            "实际错误：{}",
            err.message
        );
    }

    #[test]
    fn hir_composite即使存在初始化也不调用它() {
        let source = "\
模型 点
    属性 整数 横
    属性 整数 纵
结束
定义 点 的 方法 初始化(整数 横, 整数 纵)
    自己.横 = 横
    自己.纵 = 纵
结束
变量 p = 点{横: 3}
[p.横, p.纵]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![Object::Int(3), Object::Nil])
        );
    }

    #[test]
    fn hir单嵌入提升字段方法与嵌入名子对象执行对拍() {
        let source = "\
模型 基础部件
    公开 属性 字符串 编号
    属性 字符串 备注
结束
定义 基础部件 的 方法 初始化(字符串 编号)
    自己.编号 = 编号
    自己.备注 = \"内置备注\"
结束
定义 基础部件 的 方法 描述() -> 字符串
    返回 \"部件:\" 加 自己.编号
结束
模型 整机
    嵌入 基础部件
    公开 属性 字符串 型号
结束
定义 整机 的 方法 初始化(字符串 编号，字符串 型号)
    自己.编号 = 编号
    自己.型号 = 型号
    自己.备注 = \"整机备注\"
结束
变量 m = 整机(\"001\", \"X1\")
变量 部分 = m.基础部件
[m.编号, m.型号, m.备注, m.描述(), 部分.编号, 部分.描述()]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Str("001".into()),
                Object::Str("X1".into()),
                Object::Str("整机备注".into()),
                Object::Str("部件:001".into()),
                Object::Str("001".into()),
                Object::Str("部件:001".into()),
            ])
        );
    }

    #[test]
    fn hir多嵌入限定访问与自身字段优先执行对拍() {
        let source = "\
模型 左件
    公开 属性 整数 宽度
结束
模型 右件
    公开 属性 整数 宽度
结束
模型 合体
    嵌入 左件
    嵌入 右件
    公开 属性 整数 宽度
结束
定义 函数 设置(任意 h)
    h.宽度 = 30
    h.左件.宽度 = 10
    h.右件.宽度 = 20
结束
变量 h = 合体()
设置(h)
[h.宽度, h.左件.宽度, h.右件.宽度]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![Object::Int(30), Object::Int(10), Object::Int(20)])
        );
    }

    #[test]
    fn hir未定义与前向嵌入保持bindclass错误对拍() {
        let cases = [
            "模型 整机\n    嵌入 缺失部件\n结束\n",
            "模型 整机\n    嵌入 后来部件\n结束\n模型 后来部件\n结束\n",
        ];
        for source in cases {
            let err = run_hir_execution_parity(source).expect_err("未登记嵌入应在 BindClass 失败");
            assert!(
                err.message.contains("嵌入的模型") && err.message.contains("未定义"),
                "实际错误：{}",
                err.message
            );
        }
    }

    #[test]
    fn hir方法默认参数执行对拍() {
        let source = "\
模型 点
    属性 整数 横
结束
定义 点 的 方法 偏移(整数 增量 = 2) -> 整数
    返回 自己.横 加 增量
结束
变量 p = 点{横: 5}
[p.偏移(), p.偏移(4)]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![Object::Int(7), Object::Int(9)])
        );
    }

    #[test]
    fn hir方法可变参数执行对拍() {
        let source = "\
模型 收集器
结束
定义 收集器 的 方法 收集(整数... 项)
    返回 项
结束
变量 c = 收集器()
c.收集(1, 2, 3)
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![Object::Int(1), Object::Int(2), Object::Int(3)])
        );
    }

    #[test]
    fn hir命名类型身份包装与构造执行对拍() {
        let source = "\
类型 状态 整数
定义 函数 类型面()
    变量 s = 状态(1)
    变量 甲、成功 = 1 转为 状态
    变量 乙、失败 = \"x\" 转为 状态
    返回 [s 是 状态, s 是 整数, 1 是 状态, 甲 是 状态, 甲 是 整数, 成功, 乙, 失败, s 加 1]
结束
类型面()
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(true),
                Object::Nil,
                Object::Bool(false),
                Object::Int(2),
            ])
        );
    }

    #[test]
    fn hir基本类型扩展默认参数可变参数与方法链执行对拍() {
        let source = "\
定义 整数 的 方法 增加(整数 增量 = 2) -> 整数
    返回 自己 加 增量
结束
定义 整数 的 方法 翻倍() -> 整数
    返回 自己 乘 2
结束
定义 整数 的 方法 收集(整数... 项)
    返回 [自己, 项]
结束
变量 n = 3
[n.增加(), n.增加(5), n.翻倍().增加(1), n.收集(4, 5)]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Int(5),
                Object::Int(8),
                Object::Int(7),
                Object::array(vec![
                    Object::Int(3),
                    Object::array(vec![Object::Int(4), Object::Int(5)]),
                ]),
            ])
        );
    }

    #[test]
    fn hir命名类型扩展优先底层同名方法且支持方法链执行对拍() {
        let source = "\
定义 状态 的 方法 标签() -> 字符串
    返回 \"状态\"
结束
类型 状态 整数
定义 整数 的 方法 标签() -> 字符串
    返回 \"整数\"
结束
定义 状态 的 方法 增加(整数 增量 = 2)
    返回 状态(自己 加 增量)
结束
变量 s = 状态(1)
变量 i = 2
[s.标签(), i.标签(), s.增加().增加(3).标签()]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::string("状态"),
                Object::string("整数"),
                Object::string("状态"),
            ])
        );
    }

    #[test]
    fn hir命名类型构造底层不匹配错误一致() {
        let source = "\
类型 状态 整数
状态(\"x\")
";
        let err = run_hir_execution_parity(source).expect_err("底层类型不匹配应报错");
        assert!(
            err.message.contains("无法转换为 状态"),
            "实际错误：{}",
            err.message
        );
    }

    #[test]
    fn hir基本与联合类型判断及转换执行对拍() {
        let source = "\
类型 标识 字符串 或 整数
定义 函数 类型面()
    变量 整数吗 = 42 是 整数
    变量 字符串吗 = 42 是 字符串
    变量 整数标识吗 = 42 是 标识
    变量 文本标识吗 = \"凡\" 是 标识
    变量 小数吗 = 42 是 小数
    变量 值、成功 = \"42\" 转为 整数
    变量 坏值、坏成功 = \"x\" 转为 整数
    返回 [整数吗, 字符串吗, 整数标识吗, 文本标识吗, 小数吗, 值, 成功, 坏值, 坏成功]
结束
类型面()
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Bool(true),
                Object::Bool(false),
                Object::Bool(true),
                Object::Bool(true),
                Object::Bool(false),
                Object::Int(42),
                Object::Bool(true),
                Object::Nil,
                Object::Bool(false),
            ])
        );
    }

    #[test]
    fn hir字符串插值典型场景执行对拍() {
        let source = "\
定义 函数 格式数量(整数 数量) -> 字符串
    返回 \"共 ${数量 乘 2} 个\"
结束
变量 名称 = \"凡语言\"
变量 数量 = 3
变量 a = 1
变量 b = 2
变量 x = 1
变量 空值 = 空
[
    \"你好，$名称\",
    格式数量(数量),
    \"$a$b\",
    \"值：$空值\",
    \"\\$x 不是 $x\",
    \"价格 $100\",
    \"和为 ${a 加 b}\"
]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::string("你好，凡语言".to_string()),
                Object::string("共 6 个".to_string()),
                Object::string("12".to_string()),
                Object::string("值：空".to_string()),
                Object::string("$x 不是 1".to_string()),
                Object::string("价格 $100".to_string()),
                Object::string("和为 3".to_string()),
            ])
        );
    }

    #[test]
    fn hir无初值声明局部多目标与模块入口执行对拍() {
        let source = "\
定义 函数 局部流程()
    变量 a
    变量 整数 b
    变量 整数 或 字符串 u
    变量 初始 = [a, b, u]
    a = 1
    b = 42
    u = \"文本\"
    变量 后续 = [a, b, u]
    变量 m, n
    变量 初始多 = [m, n]
    m = 3
    n = \"三\"
    返回 [初始, 后续, 初始多, [m, n]]
结束
变量 结果 = 局部流程()
变量 入口空
变量 入口初始 = 入口空
入口空 = 7
[结果, 入口初始, 入口空]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::array(vec![
                    Object::array(vec![Object::Nil, Object::Nil, Object::Nil]),
                    Object::array(vec![
                        Object::Int(1),
                        Object::Int(42),
                        Object::string("文本".to_string()),
                    ]),
                    Object::array(vec![Object::Nil, Object::Nil]),
                    Object::array(vec![Object::Int(3), Object::string("三".to_string())]),
                ]),
                Object::Nil,
                Object::Int(7),
            ])
        );
    }

    #[test]
    fn hir模块顶层控制流与多目标状态执行对拍() {
        let source = "\
变量 计数 = 0
如果 真 那么
    计数 = 1
否则
    计数 = 2
结束
遍历 [2, 3] 中的 项
    如果 项 等于 2 那么
        继续
    结束
    计数 = 计数 加 项
结束
当 计数 小于 0 循环
    跳出
结束
变量 甲, 乙 = 1, 2
甲, 乙 = 3, 4
变量 映射 = {\"名\": \"凡\"}
变量 名单 = [1]
映射.名 = \"改\"
名单[0] = 9
[计数, 甲, 乙, 映射.名, 名单[0]]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Int(4),
                Object::Int(3),
                Object::Int(4),
                Object::string("改".to_string()),
                Object::Int(9),
            ])
        );
    }

    #[test]
    fn hir显式方法调用多spread执行对拍() {
        let source = "\
定义 函数 收集(任意... 值)
    返回 值
结束
变量 包 = {\"收集\": 收集}
变量 更多 = [2, 3]
包.收集(1, ...更多, 4, ...[5, 6])
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Int(1),
                Object::Int(2),
                Object::Int(3),
                Object::Int(4),
                Object::Int(5),
                Object::Int(6),
            ])
        );
    }

    #[test]
    fn hir隐式接收者普通零参与展开调用执行对拍() {
        let ordinary = "\
定义 函数 翻倍(整数 x)
    返回 x 乘 2
结束
变量 包 = {\"算\": 翻倍}
包 算(21)
";
        assert_eq!(run_hir_execution_parity(ordinary).unwrap(), Object::Int(42));

        let zero_args = "\
定义 函数 答案()
    返回 42
结束
变量 包 = {\"答案\": 答案}
包 答案()
";
        assert_eq!(
            run_hir_execution_parity(zero_args).unwrap(),
            Object::Int(42)
        );

        let spread = "\
定义 函数 收集(任意... 值)
    返回 值
结束
变量 包 = {\"收集\": 收集}
变量 更多 = [2, 3]
包 收集(1, ...更多)
";
        assert_eq!(
            run_hir_execution_parity(spread).unwrap(),
            Object::array(vec![Object::Int(1), Object::Int(2), Object::Int(3)])
        );
    }

    #[test]
    fn hir间接调用字典与数组回调执行对拍() {
        let dict = "\
定义 函数 翻倍(整数 值)
    返回 值 乘 2
结束
变量 包 = {\"cb\": 翻倍}
包[\"cb\"](21)
";
        assert_eq!(run_hir_execution_parity(dict).unwrap(), Object::Int(42));

        let array = "\
定义 函数 加一(整数 值)
    返回 值 加 1
结束
变量 回调 = [加一]
回调[0](41)
";
        assert_eq!(run_hir_execution_parity(array).unwrap(), Object::Int(42));
    }

    #[test]
    fn hir间接调用展开实参执行对拍() {
        let source = "\
定义 函数 收集(任意... 值)
    返回 值
结束
变量 包 = {\"收集\": 收集}
变量 更多 = [2, 3]
包[\"收集\"](1, ...更多)
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![Object::Int(1), Object::Int(2), Object::Int(3)])
        );
    }

    #[test]
    fn hir_spawn按名任务执行对拍() {
        let no_args = format!(
            "{并发原语前缀}\n\
             定义 函数 答案()\n\
             \t返回 42\n\
             结束\n\
             变量 任务 = 启动 答案()\n\
             等待(任务)"
        );
        assert_eq!(run_hir_execution_parity(&no_args).unwrap(), Object::Int(42));

        let with_args = format!(
            "{并发原语前缀}\n\
             定义 函数 加一(整数 值)\n\
             \t返回 值 加 1\n\
             结束\n\
             变量 任务 = 启动 加一(41)\n\
             等待(任务)"
        );
        assert_eq!(
            run_hir_execution_parity(&with_args).unwrap(),
            Object::Int(42)
        );
    }

    #[test]
    fn hir_spawn成员任务执行对拍() {
        let source = format!(
            "{并发原语前缀}\n\
             定义 函数 翻倍(整数 值)\n\
             \t返回 值 乘 2\n\
             结束\n\
             变量 包 = {{\"翻倍\": 翻倍}}\n\
             变量 任务 = 启动 包.翻倍(21)\n\
             等待(任务)"
        );
        assert_eq!(run_hir_execution_parity(&source).unwrap(), Object::Int(42));
    }

    #[test]
    fn hir函数字面量回调与map_filter_reduce形态执行对拍() {
        let source = "\
定义 函数 映射(数组 列表, 任意 变换)
    变量 结果 = []
    遍历 列表 中的 项
        结果 = 结果 加 [变换(项)]
    结束
    返回 结果
结束
定义 函数 过滤(数组 列表, 任意 谓词)
    变量 结果 = []
    遍历 列表 中的 项
        如果 谓词(项) 那么
            结果 = 结果 加 [项]
        结束
    结束
    返回 结果
结束
定义 函数 归约(数组 列表, 任意 累积, 任意 初始值)
    变量 结果 = 初始值
    遍历 列表 中的 项
        结果 = 累积(结果, 项)
    结束
    返回 结果
结束
变量 名单 = [1, 2, 3, 4]
变量 翻倍 = (整数 x) => x 乘 2
变量 大于二 = (整数 x) => x 大于 2
变量 求和 = (整数 a, 整数 b) => a 加 b
变量 映射结果 = 映射(名单, 翻倍)
变量 过滤结果 = 过滤(名单, 大于二)
变量 归约结果 = 归约(名单, 求和, 0)
变量 加法器 = (整数 基) => (整数 x) => x 加 基
[映射结果, 过滤结果, 归约结果, 加法器(10)(5)]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::array(vec![
                    Object::Int(2),
                    Object::Int(4),
                    Object::Int(6),
                    Object::Int(8)
                ]),
                Object::array(vec![Object::Int(3), Object::Int(4)]),
                Object::Int(10),
                Object::Int(15),
            ])
        );
    }

    #[test]
    fn hir多个闭包共享捕获并在返回后读写执行对拍() {
        let source = "\
定义 函数 造计数器()
    变量 数 = 0
    函数 增加()
        数 = 数 加 1
        返回 数
    结束
    函数 读取()
        返回 数
    结束
    返回 [增加, 读取]
结束
变量 闭包组 = 造计数器()
变量 增加 = 闭包组[0]
变量 读取 = 闭包组[1]
变量 一 = 增加()
变量 二 = 增加()
变量 甲 = 读取()
变量 三 = 增加()
[一, 二, 三, 甲, 读取()]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Int(1),
                Object::Int(2),
                Object::Int(3),
                Object::Int(2),
                Object::Int(3),
            ])
        );
    }

    #[test]
    fn hir默认参数顶层递归与立即调用执行对拍() {
        let source = "\
定义 函数 阶乘(整数 n)
    如果 n 小于等于 1 那么
        返回 1
    结束
    返回 n 乘 阶乘(n 减 1)
结束
变量 加法 = 函数(整数 a, 整数 b = 5)
    返回 a 加 b
结束
变量 立即 = ((整数 x) => x 乘 3)(7)
[阶乘(5), 加法(2), 加法(2, 3), 立即]
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Int(120),
                Object::Int(7),
                Object::Int(5),
                Object::Int(21),
            ])
        );
    }

    #[test]
    fn hir_defer零参多参调用与实参快照执行对拍() {
        let source = "\
定义 原生(\"append\") 函数 追加(数组 记录, 任意 项)
    返回 空
结束
变量 抓到 = []
函数 无参()
    抓到 = 追加(抓到, \"无参\")
结束
函数 接收(任意 甲, 任意 乙)
    抓到 = 追加(抓到, 甲)
    抓到 = 追加(抓到, 乙)
结束
函数 执行()
    变量 甲 = \"旧甲\"
    变量 乙 = \"旧乙\"
    稍后 接收(甲, 乙)
    稍后 无参()
    甲 = \"新甲\"
    乙 = \"新乙\"
结束
执行()
抓到
";
        assert_eq!(
            run_hir_native_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::string("无参"),
                Object::string("旧甲"),
                Object::string("旧乙"),
            ])
        );
    }

    #[test]
    fn hir_defer的callee延迟解析执行对拍() {
        let source = "\
定义 原生(\"append\") 函数 追加(数组 记录, 任意 项)
    返回 空
结束
变量 抓到 = []
函数 旧回调()
    抓到 = 追加(抓到, \"旧\")
结束
函数 新回调()
    抓到 = 追加(抓到, \"新\")
结束
函数 执行()
    变量 回调 = 旧回调
    稍后 回调()
    回调 = 新回调
结束
执行()
抓到
";
        assert_eq!(
            run_hir_native_execution_parity(source).unwrap(),
            Object::array(vec![Object::string("新")])
        );
    }

    #[test]
    fn hir_defer的lifo与返回标识符重读执行对拍() {
        let source = "\
定义 原生(\"append\") 函数 追加(数组 记录, 任意 项)
    返回 空
结束
函数 取记录()
    变量 记录 = []
    稍后 函数()
        记录 = 追加(记录, \"甲\")
    结束
    稍后 函数()
        记录 = 追加(记录, \"乙\")
    结束
    返回 记录
结束
函数 取数()
    变量 数 = 1
    稍后 函数()
        数 = 数 加 10
    结束
    返回 数
结束
[取记录(), 取数()]
";
        assert_eq!(
            run_hir_native_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::array(vec![Object::string("乙"), Object::string("甲")]),
                Object::Int(11),
            ])
        );
    }

    #[test]
    fn hir_defer函数字面量共享捕获与嵌套lambda执行对拍() {
        let source = "\
函数 执行()
    变量 总计 = 0
    稍后 函数()
        变量 加倍 = (整数 x) => x 乘 2
        总计 = 总计 加 加倍(3)
    结束
    稍后 函数()
        总计 = 总计 加 5
    结束
    返回 总计
结束
执行()
";
        assert_eq!(run_hir_execution_parity(source).unwrap(), Object::Int(11));
    }

    #[test]
    fn hir模块入口defer执行对拍() {
        let source = "\
定义 函数 记录()
    返回 空
结束
稍后 记录()
42
";
        assert_eq!(run_hir_execution_parity(source).unwrap(), Object::Int(42));
    }

    #[test]
    fn hir_defer崩溃恢复的稳定消息与错误码执行对拍() {
        let source = "\
变量 拿到 = 空
函数 执行()
    稍后 函数()
        拿到 = 恢复()
    结束
    崩溃了(error(\"磁盘满\", \"IO_FULL\"))
结束
执行()
[拿到.消息, 拿到.错误码]
";
        assert_eq!(
            run_hir_native_execution_parity(source).unwrap(),
            Object::array(vec![Object::string("磁盘满"), Object::string("IO_FULL")])
        );
    }

    #[test]
    fn hir接口嵌入满足判断转换与方法调用执行对拍() {
        let source = "\
接口 有名的说话者
    嵌入 说话者
    嵌入 命名者
结束
接口 说话者
    方法 说话() -> 字符串
结束
接口 命名者
    方法 取名() -> 字符串
结束
模型 鹦鹉
    属性 字符串 名
结束
定义 鹦鹉 的 方法 说话() -> 字符串
    返回 \"你好\"
结束
定义 鹦鹉 的 方法 取名() -> 字符串
    返回 自己.名
结束
定义 函数 检查接口(任意 鸟)
    变量 满足 = 鸟 是 有名的说话者
    变量 转换后、成功 = 鸟 转为 有名的说话者
    返回 [满足, 成功, 转换后.说话(), 转换后.取名()]
结束
变量 鸟 = 鹦鹉{名: \"小彩\"}
检查接口(鸟)
";
        assert_eq!(
            run_hir_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::Bool(true),
                Object::Bool(true),
                Object::string("你好"),
                Object::string("小彩"),
            ])
        );
    }

    #[test]
    fn hir接口缺失与循环嵌入保持相同链接结果() {
        let missing = "\
接口 子接口
    嵌入 不存在的父接口
    方法 自身()
结束
模型 实现
结束
定义 实现 的 方法 自身()
    返回 1
结束
变量 物 = 实现{}
物 是 子接口
";
        // 现有 VM 展平失败时保留已注册的原始接口；本用例只要求两路径结果/错误一致，
        // 不在本档改变既有链接诊断或趁机统一接口边界。
        let _ = run_hir_execution_parity(missing);

        let cycle = "\
接口 甲
    嵌入 乙
结束
接口 乙
    嵌入 甲
    方法 自身()
结束
模型 实现
结束
定义 实现 的 方法 自身()
    返回 1
结束
变量 物 = 实现{}
物 是 乙
";
        let _ = run_hir_execution_parity(cycle);
    }

    #[test]
    fn hir标签参数与处理器错误传播对拍() {
        let parameter_source = "\
@标记(缺失的标签变量)
定义 函数 普通()
    返回 1
结束
普通()
";
        let err = run_hir_execution_parity(parameter_source)
            .expect_err("标签参数求值失败必须传播，不能跳过 ApplyTag");
        assert!(!err.message.is_empty());

        let handler_source = "\
定义 原生(\"tag.tagRegisterHandler\") 函数 注册(字符串 名，任意 处理)
    返回 空
结束
模型 坏标签
    属性 值
结束
函数 坏处理(任意 上下文)
    返回 上下文.标签.不存在的字段
结束
注册(\"坏标签\", 坏处理)
@坏标签
定义 函数 普通()
    返回 1
结束
普通()
";
        let err = run_hir_native_execution_parity(handler_source)
            .expect_err("处理器错误必须传播，不能假装标签未注册");
        assert!(!err.message.is_empty());
    }

    #[test]
    fn hir原生模型经codec探针往返执行对拍() {
        let source = "\
定义 原生(\"codec.echoUser\") 函数 回声用户(任意 入参)
    返回 入参
结束
定义 原生(\"codec.echoList\") 函数 回声组(任意 入参)
    返回 入参
结束
定义 原生(\"codec.user\") 模型 用户
    原生(\"name\") 属性 字符串 姓名
    属性 整数 年龄
结束
定义 原生(\"codec.team\") 模型 团队
    原生(\"name\") 属性 字符串 名称
    原生(\"成员\") 属性 成员
结束
变量 某人 = 用户{姓名: \"凡\", 年龄: 3}
变量 回来的 = 回声用户(某人)
变量 组 = 团队{名称: \"甲\", 成员: [1, 2, 3]}
变量 回来的组 = 回声组(组)
[回来的.姓名, 回来的.年龄, 回来的组.名称, 回来的组.成员]
";
        assert_eq!(
            run_hir_native_execution_parity(source).unwrap(),
            Object::array(vec![
                Object::string("凡"),
                Object::Int(3),
                Object::string("甲"),
                Object::array(vec![Object::Int(1), Object::Int(2), Object::Int(3)]),
            ])
        );
    }
}
