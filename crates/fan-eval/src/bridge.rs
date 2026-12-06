//! tree 引擎的 FFI 回调重入桥。
//!
//! FFI 跳板经 fan-object 的线程局部 hook 回到凡函数，但 hook 是 `Rc<dyn Fn>`，
//! 拿不到求值器的 `&mut self`。这里用一个线程局部的「当前求值器裸指针栈」承载：
//! [`with_interpreter`] 在执行期把求值器指针压栈，hook 取出栈顶并转调
//! `apply_function`。裸指针只在求值器存活的执行窗口内被解引用（压栈与出栈
//! 包裹整个 `run`），单线程同步重入模型下不存在悬垂访问。

use fan_ast::Position;
use fan_object::{pop_fn_call_hook, push_fn_call_hook, FnCallHook, Function, Object};
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    /// 当前线程正在执行的求值器裸指针栈（支持嵌套执行，后进先出）。
    static CURRENT_INTERPRETERS: RefCell<Vec<*mut crate::eval::Interpreter>> =
        const { RefCell::new(Vec::new()) };
}

/// 在求值器执行窗口内运行：压栈/出栈当前求值器，并保证 object 层 hook 配对。
pub(crate) fn with_interpreter<T>(
    interp: *mut crate::eval::Interpreter,
    body: impl FnOnce() -> T,
) -> T {
    CURRENT_INTERPRETERS.with(|s| s.borrow_mut().push(interp));
    let hook: FnCallHook = Rc::new(|func: Rc<Function>, args: Vec<Object>| {
        CURRENT_INTERPRETERS.with(|s| {
            let top = s.borrow().last().copied();
            let Some(ptr) = top else {
                return Err("当前没有运行中的 tree 求值器，无法执行 FFI 回调".to_string());
            };
            // SAFETY: 指针来自仍在 with_interpreter 窗口内的求值器，单线程同步重入；
            // native 调用期持有的是 Runtime 的可变借用、不是 Interpreter 的可变借用，
            // 此处取得 &mut 不与任何活跃借用冲突。
            let interp = unsafe { &mut *ptr };
            interp
                .apply_function(&Object::Func(func), args, Position::START)
                .and_then(crate::error::Flow::into_value)
                .map_err(|e| e.message)
        })
    });
    push_fn_call_hook(hook);
    let result = body();
    pop_fn_call_hook();
    CURRENT_INTERPRETERS.with(|s| {
        s.borrow_mut().pop();
    });
    result
}
