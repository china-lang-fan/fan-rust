//! VM 引擎的 FFI 回调重入桥。
//!
//! 与 tree 引擎同构：FFI 跳板经 fan-object 的线程局部 hook 回到凡函数，而 hook
//! 是 `Rc<dyn Fn>`、拿不到 VM 的 `&mut self`，故用线程局部「当前 VM 裸指针栈」
//! 承载。执行窗口内压栈，hook 取栈顶转调 [`Vm::invoke_callback`]。裸指针只在
//! VM 存活的执行窗口内被解引用，单线程同步重入，不存在悬垂访问。

use fan_object::{pop_fn_call_hook, push_fn_call_hook, FnCallHook, Function, Object};
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    /// 当前线程正在执行的 VM 裸指针栈（支持嵌套执行，后进先出）。
    static CURRENT_VMS: RefCell<Vec<*mut crate::vm::Vm<'static>>> =
        const { RefCell::new(Vec::new()) };
}

/// 在 VM 执行窗口内运行：压栈/出栈当前 VM，并保证 object 层 hook 配对。
///
/// 生命周期通过裸指针擦除：调用方保证 `vm` 在 `body` 整个执行期内有效。
pub(crate) fn with_vm<'m, T>(vm: *mut crate::vm::Vm<'m>, body: impl FnOnce() -> T) -> T {
    // SAFETY: 仅擦除生命周期以存入线程局部；解引用只发生在 with_vm 窗口内、
    // 原 Vm 仍存活时，且单线程同步访问。
    let erased: *mut crate::vm::Vm<'static> = unsafe { std::mem::transmute(vm) };
    CURRENT_VMS.with(|s| s.borrow_mut().push(erased));
    let hook: FnCallHook = Rc::new(|func: Rc<Function>, args: Vec<Object>| {
        CURRENT_VMS.with(|s| {
            let top = s.borrow().last().copied();
            let Some(ptr) = top else {
                return Err("当前没有运行中的 VM，无法执行 FFI 回调".to_string());
            };
            // SAFETY: 指针来自仍在 with_vm 窗口内的 VM，单线程同步重入；native
            // 调用期借用的是 Runtime，不是 Vm，此处取得 &mut 不与活跃借用冲突。
            let vm = unsafe { &mut *ptr };
            vm.invoke_callback(Object::Func(func), args)
                .map_err(|e| e.message)
        })
    });
    push_fn_call_hook(hook);
    let result = body();
    pop_fn_call_hook();
    CURRENT_VMS.with(|s| {
        s.borrow_mut().pop();
    });
    result
}
