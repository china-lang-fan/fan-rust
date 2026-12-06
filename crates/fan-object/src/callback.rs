//! 引擎重入桥：让 FFI 的 C 回调跳板能安全地回调凡函数。
//!
//! FFI 原生内建在整个调用期间持有 `Runtime` 的可变借用（见 fan-eval 的
//! `call_native_impl` 与 fan-vm 的 `invoke_builtin`），而 C 回调发生在该借用尚未
//! 释放的原生栈上，因此桥不能存进 `Runtime` 字段（会触发 `RefCell` 重复借用）。
//! 这里用线程局部的 hook 栈承载：引擎进入执行期压入一个能调用凡函数的闭包，
//! 执行结束弹出；fan-native 的跳板经 [`invoke_fan`] 取栈顶 hook 重入当前引擎。
//!
//! 本模块只依赖 fan-object 自身类型，不引用 fan-eval/fan-vm，保持分层单向依赖。
//! 单线程解释器模型下，hook 仅在同线程的同步调用链内被访问。

use crate::{Function, Object};
use std::cell::RefCell;
use std::rc::Rc;

/// 引擎注入的重入 hook：给定凡函数值与已封送的实参，执行并返回单个凡值。
pub type FnCallHook = Rc<dyn Fn(Rc<Function>, Vec<Object>) -> Result<Object, String>>;

thread_local! {
    /// 重入 hook 栈：支持嵌套执行（如测试内再次求值），后进先出、按层配对。
    static FN_CALL_HOOKS: RefCell<Vec<FnCallHook>> = const { RefCell::new(Vec::new()) };
}

/// 引擎进入执行期时压入重入 hook。结束时必须配对调用 [`pop_fn_call_hook`]。
pub fn push_fn_call_hook(hook: FnCallHook) {
    FN_CALL_HOOKS.with(|stack| stack.borrow_mut().push(hook));
}

/// 引擎结束执行期时弹出当前 hook。
pub fn pop_fn_call_hook() {
    FN_CALL_HOOKS.with(|stack| {
        stack.borrow_mut().pop();
    });
}

/// 当前是否已注册重入 hook（供 FFI 模块在创建回调时给出更准确的错误提示）。
pub fn has_fn_call_hook() -> bool {
    FN_CALL_HOOKS.with(|stack| !stack.borrow().is_empty())
}

/// 经栈顶 hook 重入当前引擎调用凡函数。无引擎运行（未压入 hook）时报错。
pub fn invoke_fan(func: Rc<Function>, args: Vec<Object>) -> Result<Object, String> {
    let hook = FN_CALL_HOOKS.with(|stack| stack.borrow().last().cloned());
    match hook {
        Some(hook) => hook(func, args),
        None => Err("当前没有运行中的引擎，无法执行 FFI 回调".to_string()),
    }
}

thread_local! {
    /// 当前线程正在执行的、可能触发 FFI 回调重入的原生调用深度。
    ///
    /// 引擎在调用可能重入的原生（`ffi.call`）前进入 [`enter_native_frame`] 并
    /// **释放**外层 `Runtime` 的 `RefMut`（裸指针由 Rc 保活，单线程无并发），
    /// C 回调经 hook 重入凡函数即可正常短时借用同一 `Runtime`；守卫离开作用域
    /// 自动递减，支持嵌套。
    static NATIVE_FRAME_DEPTH: RefCell<usize> = const { RefCell::new(0) };
}

/// 进入一个原生重入帧：递增计数，结束时由返回的守卫自动递减。
pub fn enter_native_frame() -> NativeFrameGuard {
    NATIVE_FRAME_DEPTH.with(|d| *d.borrow_mut() += 1);
    NativeFrameGuard(())
}

/// 原生重入帧守卫，离开作用域自动递减计数。
pub struct NativeFrameGuard(());

impl Drop for NativeFrameGuard {
    fn drop(&mut self) {
        NATIVE_FRAME_DEPTH.with(|d| *d.borrow_mut() -= 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Object;

    #[test]
    fn 无hook时回调报错() {
        // 测试可能与其他用例的 hook 共存，这里仅验证空栈分支的报错文案。
        let present = has_fn_call_hook();
        if !present {
            let err = invoke_fan(dummy_function(), vec![]).unwrap_err();
            assert!(err.contains("没有运行中的引擎"), "实际：{err}");
        }
    }

    #[test]
    fn hook后进先出且配对弹出() {
        let h1: FnCallHook = Rc::new(|_f, _a| Ok(Object::Int(1)));
        let h2: FnCallHook = Rc::new(|_f, _a| Ok(Object::Int(2)));
        push_fn_call_hook(h1);
        push_fn_call_hook(h2);
        assert!(has_fn_call_hook());
        let v2 = invoke_fan(dummy_function(), vec![]).unwrap();
        assert_eq!(v2, Object::Int(2));
        pop_fn_call_hook();
        let v1 = invoke_fan(dummy_function(), vec![]).unwrap();
        assert_eq!(v1, Object::Int(1));
        pop_fn_call_hook();
    }

    /// 构造一个最小空函数值，仅用于 hook 分发测试（hook 不实际执行它）。
    fn dummy_function() -> Rc<Function> {
        Rc::new(Function::new(
            "探针",
            Vec::new(),
            fan_ast::BlockStmt {
                pos: fan_ast::Position::START,
                statements: Vec::new(),
            },
            None,
            fan_ast::Position::START,
        ))
    }
}
