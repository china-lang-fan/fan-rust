//! 动态库 FFI 内建：让凡程序能加载并调用外部 C 动态库。
//!
//! 本模块是整个 FFI 特性的 **unsafe 集中地**。凡语言只见安全的句柄值
//! （[`HandleValue`]，仅含种类标记与唯一 id），真正的宿主资源——`dlopen`
//! 句柄、函数符号、原生缓冲——都登记在本模块的进程内注册表里，按 id 索引。
//!
//! 设计约束：
//!
//! - 句柄不透明：不提供指针算术，不与整数互转，凡语言只能经本模块内建操作。
//! - 不自动释放：句柄离开作用域不回收原生内存，调用方必须显式 `ffi.free`/关闭，
//!   避免与 C 库的所有权约定冲突造成 double-free。
//! - 最小可用：支持标量（整数/小数/字节）、C 字符串、裸内存、不透明句柄，以及
//!   按 C ABI 布局在原生内存上构造/读写的结构体（仅以指针参与调用）；回调函数指针
//!   仍留待后续。
//!
//! 内建以 `ffi.` 为模块前缀注册全名（如 `ffi.open`），经
//! `定义 原生("ffi.open")` 绑定，运行时由 `bind_native` 按完整名查表。

use fan_object::{new_error, HandleKind, HandleValue, NativeSpec, Object};
use libloading::Library;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_void, CString};
use std::rc::Rc;

/// 本模块名，与 `动态库.凡` 的原生绑定前缀、静态诊断目录一致。
pub const MODULE: &str = "ffi";

// ===========================================================================
// 类型签名：白名单内的 C 标量类型，用凡语言类型名字符串描述
// ===========================================================================

/// 一个受支持的 C 参数/返回类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CType {
    /// C 指针宽度整数，凡侧 `i64`。
    Int,
    /// C `double`，凡侧 `f64`。
    Float,
    /// C `unsigned char`，凡侧 `u8`。
    Byte,
    /// 不透明指针（句柄/缓冲/`NULL`），凡侧句柄或空。
    Ptr,
    /// `void` 返回。
    Void,
}

impl CType {
    /// 把凡语言类型名（白名单）解析为 C 类型；非法名报错。
    fn parse(name: &str) -> Result<CType, String> {
        match name.trim() {
            "整数" | "int" | "long" => Ok(CType::Int),
            "小数" | "double" | "float" => Ok(CType::Float),
            "字节" | "byte" => Ok(CType::Byte),
            "句柄" | "指针" | "ptr" | "handle" => Ok(CType::Ptr),
            "空" | "void" => Ok(CType::Void),
            other => Err(format!("不支持的 FFI 类型：{other}")),
        }
    }

    /// 该类型在原生内存中占据的字节宽度，用于读写前的缓冲边界检查。
    /// `Void` 无宽度（读写前已被单独拦截）。
    fn width(self) -> usize {
        match self {
            CType::Int => std::mem::size_of::<i64>(),
            CType::Float => std::mem::size_of::<f64>(),
            CType::Byte => std::mem::size_of::<u8>(),
            CType::Ptr => std::mem::size_of::<*mut c_void>(),
            CType::Void => 0,
        }
    }

    /// 该标量类型的自然对齐（字节）。
    fn align(self) -> usize {
        match self {
            CType::Int => std::mem::align_of::<i64>(),
            CType::Float => std::mem::align_of::<f64>(),
            CType::Byte => std::mem::align_of::<u8>(),
            CType::Ptr => std::mem::align_of::<*mut c_void>(),
            CType::Void => 1,
        }
    }
}

// ===========================================================================
// 结构体布局：按 C ABI 计算字段偏移、整体对齐与总大小
// ===========================================================================

/// 字段的类型描述：受支持的标量，或嵌套结构体（指向另一布局的指针）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldType {
    /// 标量字段（int/double/byte/ptr）。
    Scalar(CType),
    /// 嵌套结构体字段，值是指向该布局句柄 id 的指针。
    Nested(u64),
}

impl FieldType {
    /// 该字段类型占用的字节宽度；嵌套取指针宽度。
    fn width(self, layouts: &HashMap<u64, Rc<StructLayout>>) -> usize {
        match self {
            FieldType::Scalar(ty) => ty.width(),
            FieldType::Nested(id) => layouts
                .get(&id)
                .map_or(std::mem::size_of::<*mut c_void>(), |l| l.size),
        }
    }

    /// 该字段类型的对齐要求；嵌套取子布局的整体对齐。
    fn align(self, layouts: &HashMap<u64, Rc<StructLayout>>) -> usize {
        match self {
            FieldType::Scalar(ty) => ty.align(),
            FieldType::Nested(id) => layouts
                .get(&id)
                .map_or(std::mem::align_of::<*mut c_void>(), |l| l.align),
        }
    }
}

/// 结构体中的一个字段：名字、类型与宿主计算出的偏移。
#[derive(Debug, Clone)]
struct Field {
    name: String,
    ty: FieldType,
    offset: usize,
}

impl Field {
    /// 字段宽度，用于字段级边界检查。
    fn width(&self, layouts: &HashMap<u64, Rc<StructLayout>>) -> usize {
        self.ty.width(layouts)
    }
}

/// 一张 C 结构体布局图纸：字段表（保序）、总大小与整体对齐。
#[derive(Debug, Clone)]
struct StructLayout {
    fields: Vec<Field>,
    size: usize,
    align: usize,
}

impl StructLayout {
    /// 按字段声明顺序，用通用 C ABI 规则计算偏移、整体对齐与总大小。
    ///
    /// 嵌套字段的大小/对齐从已登记的 `layouts` 中取子布局；算法不依赖具体
    /// C 编译器，只用白名单类型与子布局的 size/align，双端须保持同一算法。
    fn build(fields: Vec<(String, FieldType)>, layouts: &HashMap<u64, Rc<StructLayout>>) -> Self {
        let mut offset = 0usize;
        let mut max_align = 1usize;
        let mut built = Vec::with_capacity(fields.len());
        for (name, ty) in fields {
            let falign = ty.align(layouts);
            offset = align_up(offset, falign);
            built.push(Field { name, ty, offset });
            offset += ty.width(layouts);
            max_align = max_align.max(falign);
        }
        StructLayout {
            fields: built,
            size: align_up(offset, max_align),
            align: max_align,
        }
    }

    /// 按字段名查找字段。
    fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == name)
    }
}

/// 把 `offset` 向上对齐到 `align`（`align` 为 2 的幂）。
fn align_up(offset: usize, align: usize) -> usize {
    (offset + align - 1) & !(align - 1)
}

// ===========================================================================
// 进程内资源注册表
// ===========================================================================

/// 函数符号登记：保留库的强引用以防卸载，并缓存类型签名与裸函数地址。
struct SymEntry {
    func: *mut c_void,
    // 延长库生命周期至符号移除；库在登记期间不会被卸载。
    _lib: Rc<Library>,
    ret: CType,
    params: Vec<CType>,
}

/// 原生内存登记：一块由宿主分配或外部 C 函数返回的缓冲及其容量与归属。
struct MemEntry {
    ptr: *mut c_void,
    len: usize,
    /// C 字符串缓冲（含结尾 `\0`）。
    cstring: bool,
    /// 分配时的对齐，供宿主分配器配对回收（外部指针不回收，此字段无意义）。
    align: usize,
    /// 关联的结构体布局 id（`ffi.bindLayout`/`ffi.allocStruct` 写入）。
    layout: Option<u64>,
    /// 内存归属：true=宿主分配器自管（alloc/allocStruct/cstring），
    /// false=外部 C 函数返回的裸指针，宿主从不拥有、不得回收。
    owned: bool,
}

// 裸指针不自动实现 Clone；注册表仅在单线程解释器内访问，这里显式按位复制即可。
impl Clone for MemEntry {
    fn clone(&self) -> Self {
        MemEntry {
            ptr: self.ptr,
            len: self.len,
            cstring: self.cstring,
            align: self.align,
            layout: self.layout,
            owned: self.owned,
        }
    }
}

/// 已加载动态库登记。
struct LibEntry {
    lib: Rc<Library>,
}

// 裸指针仅在本模块的 unsafe 块内解引用；注册表运行在单线程解释器内，
// 不跨线程发送（句柄值本身也是非 Send 的 Rc）。
#[derive(Default)]
struct Registry {
    libs: HashMap<u64, LibEntry>,
    syms: HashMap<u64, SymEntry>,
    mems: HashMap<u64, MemEntry>,
    /// 结构体布局句柄 id → 布局图纸。
    layouts: HashMap<u64, Rc<StructLayout>>,
}

thread_local! {
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::default());
}

// ===========================================================================
// 句柄与注册表互转辅助
// ===========================================================================

fn as_handle(o: &Object) -> Result<Rc<HandleValue>, String> {
    match o {
        Object::Handle(h) => Ok(h.clone()),
        other => Err(format!("参数必须是句柄，实际为 {}", other.kind())),
    }
}

/// 登记一块宿主自管的原生内存（`ffi.alloc`/`ffi.allocStruct`/`ffi.cstring` 产出），
/// 返回内存句柄。`owned=true`，回收走宿主分配器并按记录的对齐配对。
fn register_owned_mem(
    ptr: *mut c_void,
    len: usize,
    cstring: bool,
    align: usize,
    layout: Option<u64>,
) -> Object {
    let handle = HandleValue::new(HandleKind::Memory);
    REGISTRY.with(|r| {
        r.borrow_mut().mems.insert(
            handle.id(),
            MemEntry {
                ptr,
                len,
                cstring,
                align,
                layout,
                owned: true,
            },
        )
    });
    Object::Handle(Rc::new(handle))
}

/// 登记外部 C 函数返回的裸指针（初始长度未知），返回内存句柄。
/// `owned=false`：宿主不拥有该内存，拒绝回收，仅做读写边界登记。
fn register_external_mem(ptr: *mut c_void) -> Object {
    let handle = HandleValue::new(HandleKind::Memory);
    REGISTRY.with(|r| {
        r.borrow_mut().mems.insert(
            handle.id(),
            MemEntry {
                ptr,
                len: 0,
                cstring: false,
                align: 1,
                layout: None,
                owned: false,
            },
        )
    });
    Object::Handle(Rc::new(handle))
}

/// 取回内存登记项；句柄无效或已释放时报错。
fn lookup_mem_entry(id: u64) -> Result<MemEntry, String> {
    REGISTRY.with(|r| {
        r.borrow()
            .mems
            .get(&id)
            .cloned()
            .ok_or_else(|| "内存句柄无效或已释放".to_string())
    })
}

/// 取回内存登记项的裸指针；句柄无效或已释放时报错。
fn lookup_mem(id: u64) -> Result<*mut c_void, String> {
    Ok(lookup_mem_entry(id)?.ptr)
}

/// 校验句柄缓冲足以承载一个 `ty` 标量。
///
/// - 句柄有效但登记大小为 0：来自外部 C 函数返回的裸指针，宿主不知其长度，
///   拒绝裸读写，提示先用 `ffi.attachSize` 声明大小。
/// - 登记大小不足类型宽度：返回明确的容量错误，避免 unsafe 越界破坏堆。
fn check_mem_bounds(entry: &MemEntry, ty: CType) -> Result<(), String> {
    let need = ty.width();
    if entry.len == 0 {
        return Err(
            "该内存句柄大小未知（外部指针），请先用 ffi.attachSize 声明大小后再读写".to_string(),
        );
    }
    if entry.len < need {
        return Err(format!(
            "缓冲 {} 字节不足以读写该类型（需 {} 字节）",
            entry.len, need
        ));
    }
    Ok(())
}

/// 句柄转 C 指针参数：内存句柄取登记指针，空值转 NULL。
fn handle_to_ptr(o: &Object) -> Result<usize, String> {
    match o {
        Object::Nil => Ok(0),
        Object::Handle(h) if h.kind() == HandleKind::Memory => {
            lookup_mem(h.id()).map(|p| p as usize)
        }
        Object::Handle(_) => Err("只有内存句柄能作为指针参数传递".to_string()),
        other => Err(format!("指针参数必须是句柄或空，实际为 {}", other.kind())),
    }
}

/// 取回布局登记项；句柄不是布局种类或已失效时报错。
fn lookup_layout(id: u64) -> Result<Rc<StructLayout>, String> {
    REGISTRY.with(|r| {
        r.borrow()
            .layouts
            .get(&id)
            .cloned()
            .ok_or_else(|| "布局句柄无效".to_string())
    })
}

/// 解析结构体原语的前两个参数：内存句柄（返回其 id）与布局句柄（返回布局）。
fn memory_and_layout(mem: &Object, layout: &Object) -> Result<(u64, Rc<StructLayout>), String> {
    let mem_handle = as_handle(mem)?;
    if mem_handle.kind() != HandleKind::Memory {
        return Err("第一个参数必须是内存句柄".to_string());
    }
    let layout_handle = as_handle(layout)?;
    if layout_handle.kind() != HandleKind::Layout {
        return Err("第二个参数必须是布局句柄".to_string());
    }
    let layout = lookup_layout(layout_handle.id())?;
    Ok((mem_handle.id(), layout))
}

/// 在内存登记项上定位布局字段，并做字段级边界检查。
/// 返回字段相对缓冲基址的裸指针与字段类型。
///
/// # Safety
/// 调用方仅在本函数返回的指针上做不超过 `field.width()` 的读写；边界已校验
/// `offset + width <= entry.len`，不会越界。
fn field_ptr(
    entry: &MemEntry,
    layout: &StructLayout,
    field_name: &str,
    layouts: &HashMap<u64, Rc<StructLayout>>,
) -> Result<(*mut c_void, FieldType), String> {
    let field = layout
        .field(field_name)
        .ok_or_else(|| format!("布局中不存在字段：{field_name}"))?;
    let width = field.width(layouts);
    if field.offset + width > entry.len {
        return Err(format!(
            "字段 {field_name} 访问越界：偏移 {} + 宽度 {} 超过缓冲容量 {}",
            field.offset, width, entry.len
        ));
    }
    // SAFETY: entry.ptr 指向有效缓冲，上面已确认 offset+width 在容量内。
    let ptr = unsafe { entry.ptr.add(field.offset) };
    Ok((ptr, field.ty))
}

// ===========================================================================
// 参数封送与调用分派
// ===========================================================================

/// 按声明的 C 类型把单个凡值封送为指针宽度的整数载体（usize）。
/// 浮点参数不在此处理，由分派宏按 f64 传入。
fn marshal_int(o: &Object, ty: CType) -> Result<usize, String> {
    let o = o.unwrap_named();
    match ty {
        CType::Int => o
            .as_int()
            .map(|v| v as usize)
            .ok_or_else(|| format!("整数参数实际为 {}", o.kind())),
        CType::Byte => match &o {
            Object::Byte(b) => Ok(*b as usize),
            Object::Int(v) if (0..=255).contains(v) => Ok(*v as usize),
            _ => Err(format!("字节参数实际为 {}", o.kind())),
        },
        CType::Ptr => handle_to_ptr(&o),
        CType::Float => Err("浮点参数应走 f64 分派".to_string()),
        CType::Void => Err("void 不能作为参数类型".to_string()),
    }
}

/// 取浮点参数。
fn marshal_float(o: &Object) -> Result<f64, String> {
    o.unwrap_named()
        .as_float()
        .ok_or_else(|| format!("小数参数实际为 {}", o.kind()))
}

/// 按返回类型把整数/浮点载体解包回凡值。
fn unmarshal_ret(ty: CType, int_ret: isize, float_ret: f64) -> Object {
    match ty {
        CType::Int => Object::Int(int_ret as i64),
        CType::Float => Object::Float(float_ret),
        CType::Byte => Object::Byte((int_ret as u64 & 0xff) as u8),
        CType::Ptr => {
            if int_ret == 0 {
                Object::Nil
            } else {
                // 返回的裸指针登记为外部所有（长度未知，读写边界由调用方负责）。
                register_external_mem(int_ret as *mut c_void)
            }
        }
        CType::Void => Object::Nil,
    }
}

// ---------------------------------------------------------------------------
// 类型化调用分派：嵌套 match 树（每个参数位在两个具体 ABI 类型间选择）
//
// 难点：参数位是 f64 还是 usize 由运行时 CType 决定，而 extern "C" 函数指针类型
// 必须编译期固定，stable Rust 不允许类型位置的运行时分支，也无法运行时部分应用
// C 函数。方案：参数先封送进 [`Slot`]，再用声明宏按字面量参数索引递归展开一棵
// match 树——每个参数位在 usize/f64 两个**具体类型**间分支，类型/实参按序累积，
// 叶层得到完全具体的 extern 签名后单次调用。所有签名编译期单态化，C ABI 传参
// 寄存器正确，外部函数只调用一次。
// ---------------------------------------------------------------------------

/// 已封送的参数槽：整数/字节/指针为 usize，小数为 f64。
#[derive(Clone, Copy)]
enum Slot {
    Int(usize),
    Float(f64),
}

fn slot_of(o: &Object, ty: CType) -> Result<Slot, String> {
    if ty == CType::Float {
        marshal_float(o).map(Slot::Float)
    } else {
        marshal_int(o, ty).map(Slot::Int)
    }
}

/// 叶层：类型与实参已全部具体化，转成 extern 指针调用一次。
macro_rules! ffi_leaf {
    ($func:expr, $ret:ty, [$($ty:ty),*], [$($val:expr),*]) => {{
        let f: extern "C" fn($($ty),*) -> $ret = std::mem::transmute($func);
        f($($val),*)
    }};
}

/// 递归步：处理下一个字面量索引位，按 Slot 选具体类型并继续累积。
macro_rules! ffi_step {
    // 终止：无剩余索引
    ($func:expr,$slots:expr,$ret:ty; $($ty:ty),*; $($val:expr),* ;) => {
        ffi_leaf!($func,$ret,[$($ty),*],[$($val),*])
    };
    // 递归：当前位 $idx
    ($func:expr,$slots:expr,$ret:ty; $($ty:ty),*; $($val:expr),* ; $idx:tt $($rest:tt)*) => {
        match $slots[$idx] {
            Slot::Int(v) => ffi_step!($func,$slots,$ret;
                $($ty,)* usize; $($val,)* v ; $($rest)*),
            Slot::Float(v) => ffi_step!($func,$slots,$ret;
                $($ty,)* f64; $($val,)* v ; $($rest)*),
        }
    };
}

/// 实际调用入口，unsafe 集中于此。按参数个数选择对应索引序列（一期最多 6 参）。
unsafe fn invoke(entry: &SymEntry, args: &[Object]) -> Result<Object, String> {
    if args.len() != entry.params.len() {
        return Err(format!(
            "参数数量不符：函数需要 {} 个，实际 {} 个",
            entry.params.len(),
            args.len()
        ));
    }
    // 先把全部实参按声明类型封送成槽位。
    let mut slots: Vec<Slot> = Vec::with_capacity(args.len());
    for (o, ty) in args.iter().zip(entry.params.iter()) {
        slots.push(slot_of(o, *ty)?);
    }
    let func = entry.func;
    let slots = &slots[..];

    // 整数/字节/指针/void 返回走 isize；小数返回走 f64。两路径都只调用一次。
    if entry.ret == CType::Float {
        let r: f64 = match args.len() {
            0 => {
                let f: extern "C" fn() -> f64 = std::mem::transmute(func);
                f()
            }
            1 => ffi_step!(func, slots, f64; ; ; 0),
            2 => ffi_step!(func, slots, f64; ; ; 0 1),
            3 => ffi_step!(func, slots, f64; ; ; 0 1 2),
            4 => ffi_step!(func, slots, f64; ; ; 0 1 2 3),
            5 => ffi_step!(func, slots, f64; ; ; 0 1 2 3 4),
            6 => ffi_step!(func, slots, f64; ; ; 0 1 2 3 4 5),
            n => return Err(format!("FFI 一期最多支持 6 个参数，实际 {n} 个")),
        };
        Ok(unmarshal_ret(entry.ret, 0, r))
    } else {
        let r: isize = match args.len() {
            0 => {
                let f: extern "C" fn() -> isize = std::mem::transmute(func);
                f()
            }
            1 => ffi_step!(func, slots, isize; ; ; 0),
            2 => ffi_step!(func, slots, isize; ; ; 0 1),
            3 => ffi_step!(func, slots, isize; ; ; 0 1 2),
            4 => ffi_step!(func, slots, isize; ; ; 0 1 2 3),
            5 => ffi_step!(func, slots, isize; ; ; 0 1 2 3 4),
            6 => ffi_step!(func, slots, isize; ; ; 0 1 2 3 4 5),
            n => return Err(format!("FFI 一期最多支持 6 个参数，实际 {n} 个")),
        };
        Ok(unmarshal_ret(entry.ret, r, 0.0))
    }
}

// ===========================================================================
// 内建实现：统一 (值, 错误) 双返回，成功错误位为空，失败值位为空
// ===========================================================================

fn ok(value: Object) -> Vec<Object> {
    vec![value, Object::Nil]
}

fn fail(message: String) -> Vec<Object> {
    vec![Object::Nil, new_error(message)]
}

/// ffi.open(路径) -> (库句柄, 错误)
fn builtin_open(args: Vec<Object>) -> Vec<Object> {
    let Some(path) = args.first().and_then(Object::as_str) else {
        return fail("ffi.open 需要字符串路径参数".to_string());
    };
    // SAFETY: 仅调用 dlopen/LoadLibrary 加载库，不在此处解引用任何符号。
    let lib = match unsafe { Library::new(&path) } {
        Ok(l) => Rc::new(l),
        Err(e) => return fail(format!("加载动态库失败：{e}")),
    };
    let handle = HandleValue::new(HandleKind::Library);
    REGISTRY.with(|r| {
        r.borrow_mut()
            .libs
            .insert(handle.id(), LibEntry { lib: lib.clone() });
    });
    ok(Object::Handle(Rc::new(handle)))
}

/// ffi.symbol(库句柄, 符号名, 返回类型, 参数类型...) -> (函数句柄, 错误)
fn builtin_symbol(args: Vec<Object>) -> Vec<Object> {
    if args.len() < 3 {
        return fail("ffi.symbol 至少需要 库、符号名、返回类型 三个参数".to_string());
    }
    let lib_handle = match as_handle(&args[0]) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    if lib_handle.kind() != HandleKind::Library {
        return fail("ffi.symbol 第一个参数必须是库句柄".to_string());
    }
    let Some(name) = args[1].as_str() else {
        return fail("符号名必须是字符串".to_string());
    };
    let ret = match args[2].as_str() {
        Some(s) => match CType::parse(&s) {
            Ok(t) => t,
            Err(e) => return fail(e),
        },
        None => return fail("返回类型必须是字符串".to_string()),
    };
    let mut params = Vec::with_capacity(args.len() - 3);
    for a in &args[3..] {
        match a.as_str() {
            Some(s) => match CType::parse(&s) {
                Ok(CType::Void) => return fail("void 不能作为参数类型".to_string()),
                Ok(t) => params.push(t),
                Err(e) => return fail(e),
            },
            None => return fail("参数类型必须是字符串".to_string()),
        }
    }
    if params.len() > 6 {
        return fail("FFI 一期最多支持 6 个参数".to_string());
    }

    let lib = REGISTRY.with(|r| r.borrow().libs.get(&lib_handle.id()).map(|e| e.lib.clone()));
    let Some(lib) = lib else {
        return fail("库句柄无效或已关闭".to_string());
    };
    // SAFETY: 取符号地址但不调用；库由注册表强引用保活，地址在库关闭前有效。
    // 先以零参函数指针类型取符号，转裸地址存入注册表，实际签名在 invoke 还原。
    let func: *mut c_void = unsafe {
        let sym: Result<libloading::Symbol<unsafe extern "C" fn()>, _> = lib.get(name.as_bytes());
        match sym {
            Ok(s) => *s as usize as *mut c_void,
            Err(e) => return fail(format!("找不到符号 {name}：{e}")),
        }
    };
    let handle = HandleValue::new(HandleKind::Symbol);
    REGISTRY.with(|r| {
        r.borrow_mut().syms.insert(
            handle.id(),
            SymEntry {
                func,
                _lib: lib,
                ret,
                params,
            },
        )
    });
    ok(Object::Handle(Rc::new(handle)))
}

/// ffi.call(函数句柄, 任意... 参数) -> (返回值, 错误)
fn builtin_call(args: Vec<Object>) -> Vec<Object> {
    let Some(first) = args.first() else {
        return fail("ffi.call 需要函数句柄参数".to_string());
    };
    let sym_handle = match as_handle(first) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    if sym_handle.kind() != HandleKind::Symbol {
        return fail("ffi.call 第一个参数必须是函数句柄".to_string());
    }
    let call_args = &args[1..];
    // 先取出符号所需数据并立即结束注册表借用：invoke 期间若 C 函数返回指针，
    // unmarshal_ret 会 register_mem 再次借用同一 RefCell，借用不能跨调用持有。
    // 克隆 Rc<Library> 保证库在本次调用期间不被卸载。
    let (func, ret, params, _lib) = {
        let outcome = REGISTRY.with(|r| {
            let registry = r.borrow();
            let entry = registry
                .syms
                .get(&sym_handle.id())
                .ok_or_else(|| "函数句柄无效或已释放".to_string())?;
            Ok((
                entry.func,
                entry.ret,
                entry.params.clone(),
                entry._lib.clone(),
            ))
        });
        match outcome {
            Ok(data) => data,
            Err(e) => return fail(e),
        }
    };
    let local_entry = SymEntry {
        func,
        _lib,
        ret,
        params,
    };
    // SAFETY: 指针与签名来自 ffi.symbol，库被强引用保活；封送与 ABI
    // 正确性由 invoke 的类型化 transmute 保证。
    let outcome = unsafe { invoke(&local_entry, call_args) };
    match outcome {
        Ok(v) => ok(v),
        Err(e) => fail(e),
    }
}

/// ffi.alloc(字节数) -> (内存句柄, 错误)
fn builtin_alloc(args: Vec<Object>) -> Vec<Object> {
    let Some(n) = args.first().and_then(Object::as_int) else {
        return fail("ffi.alloc 需要整数字节数".to_string());
    };
    if n <= 0 {
        return fail("分配字节数必须为正数".to_string());
    }
    let layout = match std::alloc::Layout::from_size_align(n as usize, 1) {
        Ok(l) => l,
        Err(e) => return fail(format!("内存布局无效：{e}")),
    };
    // SAFETY: 尺寸来自上面校验过的非零正整数，对齐为 1。
    let ptr = unsafe { std::alloc::alloc(layout) };
    if ptr.is_null() {
        return fail("内存分配失败".to_string());
    }
    ok(register_owned_mem(
        ptr as *mut c_void,
        n as usize,
        false,
        1,
        None,
    ))
}

/// ffi.free(内存句柄) -> 错误
fn builtin_free(args: Vec<Object>) -> Vec<Object> {
    let handle = match args.first().map(as_handle) {
        Some(Ok(h)) => h,
        Some(Err(e)) => return fail(e),
        None => return fail("ffi.free 需要内存句柄".to_string()),
    };
    if handle.kind() != HandleKind::Memory {
        return fail("ffi.free 只能释放内存句柄".to_string());
    }
    let removed = REGISTRY.with(|r| r.borrow_mut().mems.remove(&handle.id()));
    let Some(entry) = removed else {
        return fail("内存句柄无效或已释放".to_string());
    };
    if let Err(e) = dealloc_owned(&entry) {
        // 回收被拒绝：把登记项放回，保持句柄仍可查、不丢失外部指针登记。
        REGISTRY.with(|r| r.borrow_mut().mems.insert(handle.id(), entry));
        return fail(e);
    }
    ok(Object::Nil)
}

/// 回收一块宿主自管内存。外部所有（`owned == false`）的指针拒绝回收，
/// 杜绝跨分配器 `dealloc` 的未定义行为。
fn dealloc_owned(entry: &MemEntry) -> Result<(), String> {
    if !entry.owned {
        return Err(
            "外部内存不由宿主分配，不能用 ffi.free/ffi.freeStruct 释放，请用对应 C 库的释放函数"
                .to_string(),
        );
    }
    // SAFETY: 指针、容量与对齐来自宿主分配（ffi.alloc/ffi.allocStruct/ffi.cstring），
    // 同一分配器、同一 layout 配对回收，且登记项已从注册表移除、仅释放一次。
    unsafe {
        if entry.cstring {
            drop(CString::from_raw(entry.ptr as *mut std::os::raw::c_char));
        } else {
            let layout =
                std::alloc::Layout::from_size_align_unchecked(entry.len.max(1), entry.align.max(1));
            std::alloc::dealloc(entry.ptr as *mut u8, layout);
        }
    }
    Ok(())
}

/// 按类型读单值。
/// SAFETY: 调用方保证 ptr 指向至少对应类型宽度的有效内存。
unsafe fn read_typed(ptr: *mut c_void, ty: CType) -> Object {
    match ty {
        CType::Int => Object::Int(std::ptr::read(ptr as *const i64)),
        CType::Float => Object::Float(std::ptr::read(ptr as *const f64)),
        CType::Byte => Object::Byte(std::ptr::read(ptr as *const u8)),
        CType::Ptr => {
            let p = std::ptr::read(ptr as *const *mut c_void);
            if p.is_null() {
                Object::Nil
            } else {
                register_external_mem(p)
            }
        }
        CType::Void => Object::Nil,
    }
}

/// ffi.read(内存句柄, 类型) -> (值, 错误)
fn builtin_read(args: Vec<Object>) -> Vec<Object> {
    if args.len() < 2 {
        return fail("ffi.read 需要 内存句柄、类型 两个参数".to_string());
    }
    let handle = match as_handle(&args[0]) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let Some(type_name) = args[1].as_str() else {
        return fail("类型必须是字符串".to_string());
    };
    let ty = match CType::parse(&type_name) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    if ty == CType::Void {
        return fail("void 不能读取".to_string());
    }
    let entry = match lookup_mem_entry(handle.id()) {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    if let Err(e) = check_mem_bounds(&entry, ty) {
        return fail(e);
    }
    let ptr = entry.ptr;
    // SAFETY: 句柄指向注册表管理的有效缓冲，边界检查已确认容量足够。
    ok(unsafe { read_typed(ptr, ty) })
}

/// ffi.write(内存句柄, 类型, 值) -> 错误
fn builtin_write(args: Vec<Object>) -> Vec<Object> {
    if args.len() < 3 {
        return fail("ffi.write 需要 内存句柄、类型、值 三个参数".to_string());
    }
    let handle = match as_handle(&args[0]) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let Some(type_name) = args[1].as_str() else {
        return fail("类型必须是字符串".to_string());
    };
    let ty = match CType::parse(&type_name) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    let entry = match lookup_mem_entry(handle.id()) {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    if let Err(e) = check_mem_bounds(&entry, ty) {
        return fail(e);
    }
    let ptr = entry.ptr;
    let value = args[2].unwrap_named();
    // SAFETY: 句柄指向可写缓冲，边界检查已确认容量足够容纳该类型。
    unsafe {
        match ty {
            CType::Int => {
                let Some(v) = value.as_int() else {
                    return fail(format!("整数写入值实际为 {}", value.kind()));
                };
                std::ptr::write(ptr as *mut i64, v);
            }
            CType::Float => {
                let Some(v) = value.as_float() else {
                    return fail(format!("小数写入值实际为 {}", value.kind()));
                };
                std::ptr::write(ptr as *mut f64, v);
            }
            CType::Byte => match &value {
                Object::Byte(b) => std::ptr::write(ptr as *mut u8, *b),
                Object::Int(v) if (0..=255).contains(v) => {
                    std::ptr::write(ptr as *mut u8, *v as u8)
                }
                _ => return fail(format!("字节写入值实际为 {}", value.kind())),
            },
            CType::Ptr => {
                let target = match handle_to_ptr(&value) {
                    Ok(p) => p as *mut c_void,
                    Err(e) => return fail(e),
                };
                std::ptr::write(ptr as *mut *mut c_void, target);
            }
            CType::Void => return fail("void 不能写入".to_string()),
        }
    }
    ok(Object::Nil)
}

/// ffi.attachSize(内存句柄, 字节数) -> 错误
///
/// 为外部 C 函数返回的、大小未知（登记长度为 0）的裸指针句柄声明容量，声明后
/// 才能通过 ffi.read/ffi.write 做带边界检查的读写。只允许对大小未知的句柄声明
/// 一次；由 ffi.alloc/ffi.cstring 自管的缓冲容量固定，不可篡改，防止借改长度
/// 绕过边界检查。
fn builtin_attach_size(args: Vec<Object>) -> Vec<Object> {
    let handle = match args.first().map(as_handle) {
        Some(Ok(h)) => h,
        Some(Err(e)) => return fail(e),
        None => return fail("ffi.attachSize 需要内存句柄、字节数两个参数".to_string()),
    };
    if handle.kind() != HandleKind::Memory {
        return fail("ffi.attachSize 只能用于内存句柄".to_string());
    }
    let Some(size) = args.get(1).and_then(Object::as_int) else {
        return fail("字节数必须是整数".to_string());
    };
    if size <= 0 {
        return fail("声明的字节数必须为正数".to_string());
    }
    let size = size as usize;
    let outcome = REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let Some(entry) = registry.mems.get_mut(&handle.id()) else {
            return Err("内存句柄无效或已释放".to_string());
        };
        if entry.len != 0 {
            return Err(format!(
                "该句柄已有确定大小（{} 字节），不能重复声明",
                entry.len
            ));
        }
        entry.len = size;
        Ok(())
    });
    match outcome {
        Ok(()) => ok(Object::Nil),
        Err(e) => fail(e),
    }
}

/// ffi.cstring(字符串) -> (内存句柄, 错误)
fn builtin_cstring(args: Vec<Object>) -> Vec<Object> {
    let Some(text) = args.first().and_then(Object::as_str) else {
        return fail("ffi.cstring 需要字符串参数".to_string());
    };
    let c = match CString::new(text) {
        Ok(c) => c,
        Err(_) => return fail("字符串不能包含 NUL 字节".to_string()),
    };
    let len = c.as_bytes_with_nul().len();
    // into_raw 后内存交注册表管理，ffi.free 时用 from_raw 回收。
    let ptr = c.into_raw() as *mut c_void;
    ok(register_owned_mem(ptr, len, true, 1, None))
}

/// ffi.toCString(内存句柄[, 长度]) -> (字符串, 错误)
/// 不给长度或长度为 0 时按 NUL 结尾读取（strlen 语义）。
fn builtin_to_cstring(args: Vec<Object>) -> Vec<Object> {
    if args.is_empty() {
        return fail("ffi.toCString 至少需要内存句柄".to_string());
    }
    let handle = match as_handle(&args[0]) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let entry = match lookup_mem_entry(handle.id()) {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    let ptr = entry.ptr;
    // 已知容量的自管缓冲（alloc/cstring）：NUL 扫描与显式长度都不得越过容量，
    // 避免读到相邻内存；外部指针（len=0）维持 NUL 结尾契约（C 字符串自带边界）。
    let cap = if entry.len > 0 { Some(entry.len) } else { None };
    // SAFETY: ptr 指向注册表管理的有效缓冲；有容量时读取被限制在容量内。
    unsafe {
        let cstr = match args.get(1).and_then(Object::as_int) {
            Some(n) if n > 0 => {
                let mut n = n as usize;
                if let Some(cap) = cap {
                    n = n.min(cap);
                }
                let bytes = std::slice::from_raw_parts(ptr as *const u8, n);
                match std::ffi::CStr::from_bytes_with_nul(bytes) {
                    Ok(c) => c,
                    Err(_) => match bounded_cstr(ptr, cap) {
                        Ok(c) => c,
                        Err(e) => return fail(e),
                    },
                }
            }
            _ => match bounded_cstr(ptr, cap) {
                Ok(c) => c,
                Err(e) => return fail(e),
            },
        };
        match cstr.to_str() {
            Ok(s) => ok(Object::string(s)),
            Err(_) => fail("C 字符串不是合法 UTF-8".to_string()),
        }
    }
}

/// 从 `ptr` 读取 NUL 结尾 C 字符串；`cap` 为 Some 时扫描不超过该容量，
/// 容量内无 NUL 则报错而非越界；为 None 时按标准 strlen 语义扫描。
///
/// # Safety
/// 调用方保证 `ptr` 指向有效内存；有 `cap` 时该范围可读。
unsafe fn bounded_cstr<'a>(
    ptr: *mut c_void,
    cap: Option<usize>,
) -> Result<&'a std::ffi::CStr, String> {
    let Some(cap) = cap else {
        return Ok(std::ffi::CStr::from_ptr(ptr as *const std::os::raw::c_char));
    };
    let bytes = std::slice::from_raw_parts(ptr as *const u8, cap);
    let nul = bytes
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| format!("缓冲 {cap} 字节内缺少 NUL 结尾，无法按 C 字符串读取"))?;
    std::ffi::CStr::from_bytes_with_nul(&bytes[..=nul])
        .map_err(|e| format!("C 字符串读取失败：{e}"))
}

// ===========================================================================
// 结构体原语：布局声明、实例分配/释放、字段读写、外部指针套布局
// ===========================================================================

/// 把字段类型值解析为 [`FieldType`]：英文标量类型串，或嵌套布局句柄。
fn parse_field_type(value: &Object) -> Result<FieldType, String> {
    match value {
        Object::Handle(h) if h.kind() == HandleKind::Layout => Ok(FieldType::Nested(h.id())),
        Object::Handle(_) => Err("字段类型句柄必须是布局句柄".to_string()),
        other => {
            let name = other.as_str().ok_or_else(|| {
                format!("字段类型必须是字符串或布局句柄，实际为 {}", other.kind())
            })?;
            let ty = CType::parse(&name)?;
            match ty {
                CType::Void => Err("void 不能作为结构体字段类型".to_string()),
                scalar => Ok(FieldType::Scalar(scalar)),
            }
        }
    }
}

/// ffi.defineLayout(字段表) -> (布局句柄, 错误)
///
/// 字段表是保序数组，每个元素为含英文键 `name`/`type` 的字典，如
/// `{"name": "x", "type": "int"}`；`type` 也可以是另一个布局句柄（嵌套）。
fn builtin_define_layout(args: Vec<Object>) -> Vec<Object> {
    let Some(table) = args.first().and_then(|o| match o {
        Object::Array(a) => Some(a.elements()),
        _ => None,
    }) else {
        return fail("ffi.defineLayout 需要字段表数组参数".to_string());
    };
    if table.is_empty() {
        return fail("字段表不能为空".to_string());
    }

    // 第一遍：解析并校验字段名/类型（不访问注册表，先做纯校验）。
    let mut parsed: Vec<(String, FieldType)> = Vec::with_capacity(table.len());
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in &table {
        let Object::Dict(dict) = item else {
            return fail("字段表的每个元素必须是含 name/type 的字典".to_string());
        };
        let name = match dict.get(&Object::string("name")).and_then(|v| v.as_str()) {
            Some(n) if !n.trim().is_empty() => n,
            _ => return fail("字段 name 必须是非空字符串".to_string()),
        };
        if !seen.insert(name.clone()) {
            return fail(format!("字段名重复：{name}"));
        }
        let Some(type_value) = dict.get(&Object::string("type")) else {
            return fail(format!("字段 {name} 缺少 type"));
        };
        let ty = match parse_field_type(&type_value) {
            Ok(t) => t,
            Err(e) => return fail(e),
        };
        parsed.push((name, ty));
    }

    // 第二遍：在注册表内按 C ABI 计算布局并登记（嵌套取已登记子布局）。
    let handle = HandleValue::new(HandleKind::Layout);
    let id = handle.id();
    REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let layout = StructLayout::build(parsed, &registry.layouts);
        registry.layouts.insert(id, Rc::new(layout));
    });
    ok(Object::Handle(Rc::new(handle)))
}

/// ffi.allocStruct(布局句柄) -> (内存句柄, 错误)
fn builtin_alloc_struct(args: Vec<Object>) -> Vec<Object> {
    let Some(layout_handle) = args.first().map(as_handle) else {
        return fail("ffi.allocStruct 需要布局句柄参数".to_string());
    };
    let layout_handle = match layout_handle {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    if layout_handle.kind() != HandleKind::Layout {
        return fail("ffi.allocStruct 参数必须是布局句柄".to_string());
    }
    let layout = match lookup_layout(layout_handle.id()) {
        Ok(l) => l,
        Err(e) => return fail(e),
    };
    let alloc_layout = match std::alloc::Layout::from_size_align(layout.size, layout.align.max(1)) {
        Ok(l) => l,
        Err(e) => return fail(format!("结构体内存布局无效：{e}")),
    };
    // SAFETY: size 来自布局计算（至少 1 字节），对齐为合法的 2 的幂。
    let ptr = unsafe { std::alloc::alloc_zeroed(alloc_layout) };
    if ptr.is_null() {
        return fail("结构体内存分配失败".to_string());
    }
    ok(register_owned_mem(
        ptr as *mut c_void,
        layout.size,
        false,
        layout.align,
        Some(layout_handle.id()),
    ))
}

/// ffi.freeStruct(内存句柄) -> 错误
///
/// 与 `ffi.free` 共用释放逻辑与来源防护，仅在命名上与 `ffi.allocStruct` 配对。
fn builtin_free_struct(args: Vec<Object>) -> Vec<Object> {
    builtin_free(args)
}

/// ffi.readField(内存句柄, 布局句柄, 字段名) -> (值, 错误)
fn builtin_read_field(args: Vec<Object>) -> Vec<Object> {
    if args.len() < 3 {
        return fail("ffi.readField 需要 内存、布局、字段名 三个参数".to_string());
    }
    let (mem_id, layout) = match memory_and_layout(&args[0], &args[1]) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let Some(field_name) = args[2].as_str() else {
        return fail("字段名必须是字符串".to_string());
    };
    // 先在注册表借用内定位字段并读出原始结果；指针/嵌套字段需在借用结束后
    // 再登记新句柄（register_external_mem 会可变借用同一 RefCell，不能嵌套）。
    let outcome = REGISTRY.with(|r| {
        let registry = r.borrow();
        let entry = registry
            .mems
            .get(&mem_id)
            .cloned()
            .ok_or_else(|| "内存句柄无效或已释放".to_string())?;
        let (ptr, ty) = field_ptr(&entry, &layout, &field_name, &registry.layouts)?;
        // SAFETY: field_ptr 已校验 ptr 处可读写该字段宽度。
        let raw = unsafe { read_field_raw(ptr, ty) };
        Ok::<_, String>(raw)
    });
    match outcome {
        Ok(RawField::Scalar(obj)) => ok(obj),
        Ok(RawField::Ptr(p)) => {
            if p.is_null() {
                ok(Object::Nil)
            } else {
                ok(register_external_mem(p))
            }
        }
        Ok(RawField::Nested(p)) => ok(register_external_mem(p)),
        Err(e) => fail(e),
    }
}

/// ffi.writeField(内存句柄, 布局句柄, 字段名, 值) -> 错误
fn builtin_write_field(args: Vec<Object>) -> Vec<Object> {
    if args.len() < 4 {
        return fail("ffi.writeField 需要 内存、布局、字段名、值 四个参数".to_string());
    }
    let (mem_id, layout) = match memory_and_layout(&args[0], &args[1]) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let Some(field_name) = args[2].as_str() else {
        return fail("字段名必须是字符串".to_string());
    };
    let value = args[3].clone();
    let outcome = REGISTRY.with(|r| {
        let registry = r.borrow();
        let entry = registry
            .mems
            .get(&mem_id)
            .cloned()
            .ok_or_else(|| "内存句柄无效或已释放".to_string())?;
        let (ptr, ty) = field_ptr(&entry, &layout, &field_name, &registry.layouts)?;
        // SAFETY: field_ptr 已校验 ptr 处可写该字段宽度。
        unsafe { write_field_typed(ptr, ty, &value, &registry.layouts) }
    });
    match outcome {
        Ok(()) => ok(Object::Nil),
        Err(e) => fail(e),
    }
}

/// ffi.bindLayout(外部内存句柄, 布局句柄) -> 错误
///
/// 仅允许对大小未知（len==0）的外部指针套用一次：声明容量并关联布局，
/// 之后即可字段读写。宿主自管的定长缓冲拒绝改绑。
fn builtin_bind_layout(args: Vec<Object>) -> Vec<Object> {
    if args.len() < 2 {
        return fail("ffi.bindLayout 需要 内存、布局 两个参数".to_string());
    }
    let (mem_id, layout) = match memory_and_layout(&args[0], &args[1]) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let layout_handle = match as_handle(&args[1]) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let size = layout.size;
    let outcome = REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let Some(entry) = registry.mems.get_mut(&mem_id) else {
            return Err("内存句柄无效或已释放".to_string());
        };
        if entry.len != 0 {
            return Err(format!(
                "该句柄已有确定大小（{} 字节），不能重复声明布局",
                entry.len
            ));
        }
        entry.len = size;
        entry.layout = Some(layout_handle.id());
        Ok(())
    });
    match outcome {
        Ok(()) => ok(Object::Nil),
        Err(e) => fail(e),
    }
}

/// 字段读取的原始结果：标量直接成值；指针/嵌套先带出裸地址，借用结束后再登记句柄。
enum RawField {
    /// 标量字段（int/double/byte）。
    Scalar(Object),
    /// 指针字段读出的地址（可能为 NULL）。
    Ptr(*mut c_void),
    /// 嵌套结构体字段的起始地址（按值内联）。
    Nested(*mut c_void),
}

/// 按字段类型读取原始字段值，不触碰注册表。
///
/// # Safety
/// 调用方保证 `ptr` 指向至少该字段宽度的有效内存。
unsafe fn read_field_raw(ptr: *mut c_void, ty: FieldType) -> RawField {
    match ty {
        FieldType::Scalar(CType::Ptr) => RawField::Ptr(std::ptr::read(ptr as *const *mut c_void)),
        FieldType::Scalar(CType::Int) => {
            RawField::Scalar(Object::Int(std::ptr::read(ptr as *const i64)))
        }
        FieldType::Scalar(CType::Float) => {
            RawField::Scalar(Object::Float(std::ptr::read(ptr as *const f64)))
        }
        FieldType::Scalar(CType::Byte) => {
            RawField::Scalar(Object::Byte(std::ptr::read(ptr as *const u8)))
        }
        FieldType::Scalar(CType::Void) => RawField::Scalar(Object::Nil),
        FieldType::Nested(_) => RawField::Nested(ptr),
    }
}

/// 按字段类型写入一个字段值。
///
/// # Safety
/// 调用方保证 `ptr` 指向至少该字段宽度的可写内存。
unsafe fn write_field_typed(
    ptr: *mut c_void,
    ty: FieldType,
    value: &Object,
    layouts: &HashMap<u64, Rc<StructLayout>>,
) -> Result<(), String> {
    match ty {
        FieldType::Scalar(scalar) => write_scalar_field(ptr, scalar, value),
        FieldType::Nested(id) => {
            // 内联嵌套结构体不支持整块按值写入，只能经指针字段引用子实例。
            let _ = (id, layouts);
            Err("嵌套结构体字段不能整块写入，请通过指针字段引用子实例".to_string())
        }
    }
}

/// 标量字段写入，复用既有类型校验规则。
///
/// # Safety
/// 调用方保证 `ptr` 指向至少该标量宽度的可写内存。
unsafe fn write_scalar_field(ptr: *mut c_void, ty: CType, value: &Object) -> Result<(), String> {
    let value = value.unwrap_named();
    match ty {
        CType::Int => {
            let Some(v) = value.as_int() else {
                return Err(format!("整数字段写入值实际为 {}", value.kind()));
            };
            std::ptr::write(ptr as *mut i64, v);
        }
        CType::Float => {
            let Some(v) = value.as_float() else {
                return Err(format!("小数字段写入值实际为 {}", value.kind()));
            };
            std::ptr::write(ptr as *mut f64, v);
        }
        CType::Byte => match &value {
            Object::Byte(b) => std::ptr::write(ptr as *mut u8, *b),
            Object::Int(v) if (0..=255).contains(v) => std::ptr::write(ptr as *mut u8, *v as u8),
            _ => return Err(format!("字节字段写入值实际为 {}", value.kind())),
        },
        CType::Ptr => {
            let target = handle_to_ptr(&value)? as *mut c_void;
            std::ptr::write(ptr as *mut *mut c_void, target);
        }
        CType::Void => return Err("void 不能作为字段类型".to_string()),
    }
    Ok(())
}

// ===========================================================================
// 内建描述符：全名带 ffi. 前缀，经 bind_native 按完整名查表
// ===========================================================================

pub fn specs() -> Vec<NativeSpec> {
    vec![
        NativeSpec::ext(
            "ffi.open",
            Some(1),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_open(a))),
        ),
        NativeSpec::ext(
            "ffi.symbol",
            None,
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_symbol(a))),
        ),
        NativeSpec::ext(
            "ffi.call",
            None,
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_call(a))),
        ),
        NativeSpec::ext(
            "ffi.alloc",
            Some(1),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_alloc(a))),
        ),
        NativeSpec::ext(
            "ffi.free",
            Some(1),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_free(a))),
        ),
        NativeSpec::ext(
            "ffi.read",
            Some(2),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_read(a))),
        ),
        NativeSpec::ext(
            "ffi.write",
            Some(3),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_write(a))),
        ),
        NativeSpec::ext(
            "ffi.cstring",
            Some(1),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_cstring(a))),
        ),
        NativeSpec::ext(
            "ffi.attachSize",
            Some(2),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_attach_size(a))),
        ),
        NativeSpec::ext(
            "ffi.toCString",
            None,
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_to_cstring(a))),
        ),
        NativeSpec::ext(
            "ffi.defineLayout",
            Some(1),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_define_layout(a))),
        ),
        NativeSpec::ext(
            "ffi.allocStruct",
            Some(1),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_alloc_struct(a))),
        ),
        NativeSpec::ext(
            "ffi.freeStruct",
            Some(1),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_free_struct(a))),
        ),
        NativeSpec::ext(
            "ffi.readField",
            Some(3),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_read_field(a))),
        ),
        NativeSpec::ext(
            "ffi.writeField",
            Some(4),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_write_field(a))),
        ),
        NativeSpec::ext(
            "ffi.bindLayout",
            Some(2),
            MODULE,
            Rc::new(|_rt, a| Ok(builtin_bind_layout(a))),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use fan_object::error_message;

    /// 取双返回值中的错误位消息；成功（错误位为空）返回 None。
    fn err_of(result: &[Object]) -> Option<String> {
        result.get(1).and_then(error_message)
    }

    /// 模拟外部 C 函数返回的裸指针：用 Rust 分配器取一块有效内存，登记长度为 0。
    /// 返回的 `Layout` 供测试结束手动回收（不能走 ffi.free，那是给自管缓冲用的）。
    fn fake_external_ptr(size: usize) -> (Object, std::alloc::Layout) {
        let layout = std::alloc::Layout::from_size_align(size, 1).unwrap();
        // SAFETY: size 非零、对齐 1，测试结束按同一 layout 手动释放。
        let ptr = unsafe { std::alloc::alloc(layout) };
        assert!(!ptr.is_null());
        (register_external_mem(ptr as *mut c_void), layout)
    }

    unsafe fn free_external(handle: &Object, layout: std::alloc::Layout) {
        let h = as_handle(handle).unwrap();
        let entry = REGISTRY
            .with(|r| r.borrow_mut().mems.remove(&h.id()))
            .unwrap();
        std::alloc::dealloc(entry.ptr as *mut u8, layout);
    }

    #[test]
    fn 小缓冲读写整数被边界检查拦截() {
        let alloc = builtin_alloc(vec![Object::Int(4)]);
        assert!(err_of(&alloc).is_none());
        let handle = alloc[0].clone();

        // 4 字节装不下 8 字节整数，读和写都应报错且不触发 unsafe 越界。
        let read = builtin_read(vec![handle.clone(), Object::string("整数")]);
        assert!(err_of(&read).is_some());
        let write = builtin_write(vec![handle.clone(), Object::string("整数"), Object::Int(7)]);
        assert!(err_of(&write).is_some());

        assert_eq!(err_of(&builtin_free(vec![handle])), None);
    }

    #[test]
    fn 容量足够时字节读写正常往返() {
        let alloc = builtin_alloc(vec![Object::Int(1)]);
        let handle = alloc[0].clone();

        let write = builtin_write(vec![
            handle.clone(),
            Object::string("字节"),
            Object::Int(200),
        ]);
        assert!(err_of(&write).is_none());
        let read = builtin_read(vec![handle.clone(), Object::string("字节")]);
        assert!(err_of(&read).is_none());
        assert_eq!(read[0], Object::Byte(200));

        assert_eq!(err_of(&builtin_free(vec![handle])), None);
    }

    #[test]
    fn 外部指针未声明大小前拒绝裸读写() {
        let (handle, layout) = fake_external_ptr(16);

        let read = builtin_read(vec![handle.clone(), Object::string("整数")]);
        assert!(err_of(&read).unwrap().contains("大小未知"));
        let write = builtin_write(vec![handle.clone(), Object::string("整数"), Object::Int(1)]);
        assert!(err_of(&write).is_some());

        // SAFETY: 测试结束手动回收模拟外部内存。
        unsafe { free_external(&handle, layout) };
    }

    #[test]
    fn 声明大小后外部指针可读写且不可重复声明() {
        let (handle, layout) = fake_external_ptr(16);

        // 声明 16 字节后即可读写 8 字节整数。
        let attach = builtin_attach_size(vec![handle.clone(), Object::Int(16)]);
        assert!(err_of(&attach).is_none());
        let write = builtin_write(vec![
            handle.clone(),
            Object::string("整数"),
            Object::Int(-42),
        ]);
        assert!(err_of(&write).is_none());
        let read = builtin_read(vec![handle.clone(), Object::string("整数")]);
        assert!(err_of(&read).is_none());
        assert_eq!(read[0], Object::Int(-42));

        // 已有确定大小，重复声明被拒绝。
        let again = builtin_attach_size(vec![handle.clone(), Object::Int(32)]);
        assert!(err_of(&again).unwrap().contains("不能重复声明"));

        // SAFETY: 测试结束手动回收模拟外部内存。
        unsafe { free_external(&handle, layout) };
    }

    #[test]
    fn 自管缓冲不能被声明大小篡改() {
        let alloc = builtin_alloc(vec![Object::Int(8)]);
        let handle = alloc[0].clone();
        let attach = builtin_attach_size(vec![handle.clone(), Object::Int(64)]);
        assert!(err_of(&attach).unwrap().contains("不能重复声明"));
        assert_eq!(err_of(&builtin_free(vec![handle])), None);
    }

    #[test]
    fn 声明大小拒绝非正数() {
        let (handle, layout) = fake_external_ptr(8);
        let zero = builtin_attach_size(vec![handle.clone(), Object::Int(0)]);
        assert!(err_of(&zero).unwrap().contains("必须为正数"));
        // SAFETY: 测试结束手动回收模拟外部内存。
        unsafe { free_external(&handle, layout) };
    }

    #[test]
    fn c字符串读取被限制在缓冲容量内() {
        // 自管缓冲 3 字节且容量内无 NUL：bounded_cstr 应在容量处报错而非越界扫描。
        let alloc = builtin_alloc(vec![Object::Int(3)]);
        let handle = alloc[0].clone();
        let entry = lookup_mem_entry(as_handle(&handle).unwrap().id()).unwrap();
        // SAFETY: 缓冲至少 3 字节，仅写入前 3 个字节。
        unsafe {
            std::ptr::write_bytes(entry.ptr as *mut u8, 65u8, 3);
            let err = bounded_cstr(entry.ptr, Some(3)).unwrap_err();
            assert!(err.contains("NUL"), "实际错误：{err}");
        }
        assert_eq!(err_of(&builtin_free(vec![handle])), None);

        // 正常 C 字符串仍可读取。
        let cstr = builtin_cstring(vec![Object::string("凡")]);
        let str_handle = cstr[0].clone();
        let back = builtin_to_cstring(vec![str_handle.clone()]);
        assert!(err_of(&back).is_none());
        assert_eq!(back[0], Object::string("凡"));
        assert_eq!(err_of(&builtin_free(vec![str_handle])), None);
    }

    #[test]
    fn 已释放句柄读写报无效错误() {
        let alloc = builtin_alloc(vec![Object::Int(8)]);
        let handle = alloc[0].clone();
        assert_eq!(err_of(&builtin_free(vec![handle.clone()])), None);
        assert!(
            err_of(&builtin_read(vec![handle.clone(), Object::string("整数")]))
                .unwrap()
                .contains("无效或已释放")
        );
    }

    // ---- 结构体布局（二期能力） ---------------------------------------------

    use fan_object::FanDict;

    /// 构造一个字段字典 `{"name": ..., "type": ...}`。
    fn field_dict(name: &str, ty: Object) -> Object {
        let mut d = FanDict::new();
        d.set(Object::string("name"), Object::string(name));
        d.set(Object::string("type"), ty);
        Object::Dict(d)
    }

    /// 用字段表调用 defineLayout，返回布局句柄（断言成功）。
    fn define(fields: Vec<Object>) -> Object {
        let result = builtin_define_layout(vec![Object::array(fields)]);
        assert_eq!(err_of(&result), None, "定义布局不应失败");
        result[0].clone()
    }

    /// 取布局句柄对应的登记布局。
    fn layout_of(handle: &Object) -> Rc<StructLayout> {
        let id = as_handle(handle).unwrap().id();
        lookup_layout(id).unwrap()
    }

    #[test]
    fn 布局遵循c对齐填充规则() {
        // [byte, int]：byte 在 0，int 需对齐到 8，总大小 16。
        let padded = define(vec![
            field_dict("标记", Object::string("byte")),
            field_dict("数值", Object::string("int")),
        ]);
        let layout = layout_of(&padded);
        assert_eq!(layout.size, 16);
        assert_eq!(layout.align, 8);
        assert_eq!(layout.field("标记").unwrap().offset, 0);
        assert_eq!(layout.field("数值").unwrap().offset, 8);

        // [int, byte]：int 在 0，byte 在 8，尾部填充到 16。
        let other = define(vec![
            field_dict("数值", Object::string("int")),
            field_dict("标记", Object::string("byte")),
        ]);
        let layout = layout_of(&other);
        assert_eq!(layout.size, 16);
        assert_eq!(layout.field("数值").unwrap().offset, 0);
        assert_eq!(layout.field("标记").unwrap().offset, 8);
    }

    #[test]
    fn 嵌套布局取子布局大小与对齐() {
        let inner = define(vec![
            field_dict("x", Object::string("double")),
            field_dict("y", Object::string("double")),
        ]);
        // 外层：一个 byte 后内联一个子布局（align=8，size=16）。
        let outer = define(vec![
            field_dict("标记", Object::string("byte")),
            field_dict("中心点", inner),
        ]);
        let layout = layout_of(&outer);
        assert_eq!(layout.align, 8);
        assert_eq!(layout.field("中心点").unwrap().offset, 8);
        assert_eq!(layout.size, 24);
    }

    #[test]
    fn 字段表非法情形被拒绝() {
        // 空字段表。
        assert!(err_of(&builtin_define_layout(vec![Object::array(vec![])])).is_some());
        // 元素不是字典。
        let bad_elem = builtin_define_layout(vec![Object::array(vec![Object::Int(1)])]);
        assert!(err_of(&bad_elem).is_some());
        // 字段名重复。
        let dup = builtin_define_layout(vec![Object::array(vec![
            field_dict("x", Object::string("int")),
            field_dict("x", Object::string("byte")),
        ])]);
        assert!(err_of(&dup).unwrap().contains("重复"));
        // void 被拒绝。
        let void = builtin_define_layout(vec![Object::array(vec![field_dict(
            "v",
            Object::string("void"),
        )])]);
        assert!(err_of(&void).is_some());
        // 非法类型串。
        let unknown = builtin_define_layout(vec![Object::array(vec![field_dict(
            "v",
            Object::string("nope"),
        )])]);
        assert!(err_of(&unknown).is_some());
    }

    #[test]
    fn 非布局句柄不能分配实例() {
        let mem = builtin_alloc(vec![Object::Int(8)]);
        let result = builtin_alloc_struct(vec![mem[0].clone()]);
        assert!(err_of(&result).unwrap().contains("布局句柄"));
        assert_eq!(err_of(&builtin_free(vec![mem[0].clone()])), None);
    }

    #[test]
    fn 实例零初始化且字段读写往返() {
        let layout = define(vec![
            field_dict("a", Object::string("int")),
            field_dict("b", Object::string("double")),
            field_dict("c", Object::string("byte")),
        ]);
        let alloc = builtin_alloc_struct(vec![layout.clone()]);
        assert_eq!(err_of(&alloc), None);
        let instance = alloc[0].clone();

        // 零初始化：写入前读回 0。
        let zero = builtin_read_field(vec![instance.clone(), layout.clone(), Object::string("a")]);
        assert_eq!(zero[0], Object::Int(0));

        // 三种标量写入后读回一致。
        assert_eq!(
            err_of(&builtin_write_field(vec![
                instance.clone(),
                layout.clone(),
                Object::string("a"),
                Object::Int(-123),
            ])),
            None
        );
        assert_eq!(
            err_of(&builtin_write_field(vec![
                instance.clone(),
                layout.clone(),
                Object::string("b"),
                Object::Float(2.5),
            ])),
            None
        );
        assert_eq!(
            err_of(&builtin_write_field(vec![
                instance.clone(),
                layout.clone(),
                Object::string("c"),
                Object::Int(250),
            ])),
            None
        );
        let ra = builtin_read_field(vec![instance.clone(), layout.clone(), Object::string("a")]);
        assert_eq!(ra[0], Object::Int(-123));
        let rb = builtin_read_field(vec![instance.clone(), layout.clone(), Object::string("b")]);
        assert_eq!(rb[0], Object::Float(2.5));
        let rc = builtin_read_field(vec![instance.clone(), layout.clone(), Object::string("c")]);
        assert_eq!(rc[0], Object::Byte(250));

        // 不存在的字段报错。
        let missing =
            builtin_read_field(vec![instance.clone(), layout.clone(), Object::string("无")]);
        assert!(err_of(&missing).unwrap().contains("不存在"));

        // 类型不符报错。
        let bad_type = builtin_write_field(vec![
            instance.clone(),
            layout.clone(),
            Object::string("a"),
            Object::string("不是整数"),
        ]);
        assert!(err_of(&bad_type).is_some());
        let bad_byte = builtin_write_field(vec![
            instance.clone(),
            layout.clone(),
            Object::string("c"),
            Object::Int(256),
        ]);
        assert!(err_of(&bad_byte).is_some());

        // freeStruct 配对释放，释放后句柄失效。
        assert_eq!(err_of(&builtin_free_struct(vec![instance.clone()])), None);
        let after = builtin_read_field(vec![instance, layout, Object::string("a")]);
        assert!(err_of(&after).unwrap().contains("无效或已释放"));
    }

    #[test]
    fn 指针字段以句柄封送() {
        let layout = define(vec![field_dict("next", Object::string("ptr"))]);
        let instance = builtin_alloc_struct(vec![layout.clone()])[0].clone();
        let target = builtin_alloc(vec![Object::Int(8)])[0].clone();

        // 写入句柄，读回应得到指向同一地址的内存句柄。
        assert_eq!(
            err_of(&builtin_write_field(vec![
                instance.clone(),
                layout.clone(),
                Object::string("next"),
                target.clone(),
            ])),
            None
        );
        let read = builtin_read_field(vec![
            instance.clone(),
            layout.clone(),
            Object::string("next"),
        ]);
        assert_eq!(err_of(&read), None);
        let back_handle = as_handle(&read[0]).unwrap();
        let target_handle = as_handle(&target).unwrap();
        assert_eq!(
            lookup_mem(back_handle.id()).unwrap(),
            lookup_mem(target_handle.id()).unwrap()
        );

        // 写空值读回空。
        assert_eq!(
            err_of(&builtin_write_field(vec![
                instance.clone(),
                layout.clone(),
                Object::string("next"),
                Object::Nil,
            ])),
            None
        );
        let nil_read = builtin_read_field(vec![instance.clone(), layout, Object::string("next")]);
        assert_eq!(nil_read[0], Object::Nil);

        assert_eq!(err_of(&builtin_free(vec![instance])), None);
        assert_eq!(err_of(&builtin_free(vec![target])), None);
    }

    #[test]
    fn 布局句柄不能当指针传() {
        let layout = define(vec![field_dict("x", Object::string("int"))]);
        let err = handle_to_ptr(&layout).unwrap_err();
        assert!(err.contains("只有内存句柄"));
    }

    #[test]
    fn 外部指针套用布局后可读写且只能套一次() {
        let layout = define(vec![field_dict("值", Object::string("int"))]);
        let (external, raw_layout) = fake_external_ptr(16);

        // 套布局前字段读写被边界拦截（len==0）。
        let before =
            builtin_read_field(vec![external.clone(), layout.clone(), Object::string("值")]);
        assert!(err_of(&before).is_some());

        // 套用成功后可写字段。
        assert_eq!(
            err_of(&builtin_bind_layout(vec![external.clone(), layout.clone()])),
            None
        );
        assert_eq!(
            err_of(&builtin_write_field(vec![
                external.clone(),
                layout.clone(),
                Object::string("值"),
                Object::Int(99),
            ])),
            None
        );
        let read = builtin_read_field(vec![external.clone(), layout.clone(), Object::string("值")]);
        assert_eq!(read[0], Object::Int(99));

        // 第二次套用被拒绝（已有确定大小）。
        let again = builtin_bind_layout(vec![external.clone(), layout]);
        assert!(err_of(&again).unwrap().contains("不能重复声明"));

        // SAFETY: 测试结束手动回收模拟外部内存。
        unsafe { free_external(&external, raw_layout) };
    }

    #[test]
    fn 自管实例不能改绑布局() {
        let layout = define(vec![field_dict("x", Object::string("int"))]);
        let instance = builtin_alloc_struct(vec![layout.clone()])[0].clone();
        let rebound = builtin_bind_layout(vec![instance.clone(), layout.clone()]);
        assert!(err_of(&rebound).unwrap().contains("不能重复声明"));
        assert_eq!(err_of(&builtin_free_struct(vec![instance])), None);
    }

    #[test]
    fn 外部指针拒绝宿主释放() {
        let (external, raw_layout) = fake_external_ptr(16);
        // ffi.free 与 ffi.freeStruct 都必须拒绝外部指针，且登记项保留。
        let by_free = builtin_free(vec![external.clone()]);
        assert!(err_of(&by_free).unwrap().contains("外部内存不由宿主分配"));
        let by_free_struct = builtin_free_struct(vec![external.clone()]);
        assert!(err_of(&by_free_struct).is_some());
        // 登记项仍在：仍能查到该句柄。
        let id = as_handle(&external).unwrap().id();
        assert!(lookup_mem_entry(id).is_ok());
        // SAFETY: 测试结束手动回收模拟外部内存。
        unsafe { free_external(&external, raw_layout) };
    }
}
