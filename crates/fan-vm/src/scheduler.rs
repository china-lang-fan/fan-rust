//! 单线程协作式调度器的资源登记与管道纯数据结构（阶段 A）。
//!
//! 本模块先落地两件不依赖取指循环的基础设施：
//!
//! - [`ChanInner`]：管道的缓冲、容量、关闭标志与收发等待登记，只提供**非阻塞**
//!   尝试收发/关闭/查询等纯数据方法；真正的挂起/唤醒由调度器在 VM 侧驱动。
//! - [`Resource`] 与资源登记表：把句柄 id 映射到真实的管道/协程资源。句柄值
//!   本身（`Object::Handle`）只存种类与 id，真实资源登记于此，object crate 保持
//!   零并发逻辑。
//!
//! 阶段 A 全程单线程：不引入 `Arc`/`Send`/`Sync`，等待登记只保存协程句柄 id，
//! 协程的可执行帧/栈等可变状态在后续 fiber 落地时再补全（见 [`Resource::Fiber`]）。
//!
//! 本模块随任务组 2 先行落地，部分 API 到任务组 3/4（fiber 调度与管道原生）才被
//! 取指循环调用，故在此整体允许 dead_code 直至接线完成。
#![allow(dead_code)]

use fan_object::Object;
use std::collections::{HashMap, VecDeque};

use crate::frame::Frame;

/// 协程（fiber）的生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FiberState {
    /// 在就绪队列中等待被事件循环调度。
    Ready,
    /// 正在 VM 上运行（当前 fiber）。
    Running,
    /// 因管道不可收发/等待未完成而挂起，登记在某个等待条件上。
    Waiting,
    /// 正常结束，结果可取。
    Done,
    /// 以未恢复错误结束，错误在 `等待` 处传播。
    Failed,
}

/// 一个协作式有栈协程的完整可执行状态。
///
/// 阶段 A 单线程：fiber 把 VM 执行函数所需的全部每协程私有状态整体搬走，
/// 调度时在 VM 与 fiber 之间**交换**这些 Vec（见 `Vm` 的 swap 调度），
/// 从而不冻结 Rust 原生栈即可在不同协程间切换。共享的模块/方法表/Runtime/
/// 资源登记表仍留在 VM 上，不随 fiber 搬运。
pub struct Fiber {
    /// 生命周期状态。
    pub state: FiberState,
    /// 调用帧链（含入口帧）。
    pub frames: Vec<Frame>,
    /// 操作数栈。
    pub stack: Vec<Object>,
    /// 全帧共享的局部槽区，按帧 `slot_base` 切片。
    pub slots: Vec<Object>,
    /// 展开 `...` 的标记栈。
    pub marks: Vec<usize>,
    /// 沿本 fiber 调用栈传播的崩溃值（`崩溃了`/`恢复`）。
    pub pending_throw: Option<Object>,
    /// 本 fiber 嵌套驱动下限（与 VM 的 drive_floor 同义，随 fiber 搬运）。
    pub drive_floor: usize,
    /// 正常结束后的返回值。
    pub result: Option<Object>,
    /// 失败时携带的错误对象（未恢复的崩溃）。
    pub error: Option<Object>,
    /// 阻塞原生挂起后的恢复续体：记录挂起原生调用之后的指令偏移，以及唤醒方交付的结果。
    ///
    /// 挂起时不回退 ip（避免重取操作数错位），而是把「原生调用之后」的 ip 存于此；
    /// 唤醒方在入队就绪前写入待交付值，fiber 被换回 VM 时压栈并从该 ip 继续，
    /// 整条原生调用不重复执行、实参也无需手工压回。
    pub resume: Option<PendingResume>,
    /// `等待全部` 跨多次挂起/唤醒保留的任务组状态（随 fiber 整体 swap 搬运）。
    pub wait_all: Option<WaitAllState>,
    /// `选择` 跨挂起/唤醒保留的多路选择状态（随 fiber 整体 swap 搬运）。
    pub select: Option<SelectState>,
}

/// `等待全部` 的进行态：按句柄顺序排列的任务 id 列表。
///
/// 任务组等待是「检查→挂起→被某任务唤醒→再检查」的循环；任务数组仅在首次调用时
/// 从值栈取得，之后存于此随 fiber 搬运，避免每次唤醒都重新压入实参。
#[derive(Debug, Clone)]
pub struct WaitAllState {
    /// 按调用方句柄顺序排列的任务 fiber id（结果也按此顺序汇聚）。
    pub task_ids: Vec<u64>,
}

/// 选择分支的操作种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectOp {
    /// 管道读取分支。
    Recv,
    /// 管道发送分支。
    Send,
}

/// 一个选择分支的静态描述（从凡语描述符字典解析而来，随 fiber 搬运）。
#[derive(Debug, Clone)]
pub struct SelectBranch {
    /// 分支在源码中的声明序号（决定多就绪时的确定性优先级，越小越优先）。
    pub index: usize,
    /// 读或写。
    pub op: SelectOp,
    /// 目标管道句柄 id。
    pub chan_id: u64,
    /// 发送分支携带的待发送值；读取分支为 None。
    pub value: Option<Object>,
}

/// `选择` 的进行态：已解析的分支列表 + 是否提供了非阻塞的 `否则` 分支。
///
/// 与等待全部同理，描述符数组仅在首次进入 goSelect 时从值栈解析一次，之后随 fiber
/// 搬运；每次被某通道唤醒后整条原生重入、按声明序重新扫描。
#[derive(Debug, Clone)]
pub struct SelectState {
    /// 按声明顺序排列的分支。
    pub branches: Vec<SelectBranch>,
    /// 是否提供 `否则`（提供时全不可操作应立即返回而非挂起）。
    pub has_else: bool,
    /// 挂起期间被某通道唤醒时，由唤醒路径写入命中的分支序号；重入后直接提交该分支，
    /// 不再重新扫描（握手已在唤醒方完成，重扫会因通道恢复空态而误判为不可操作）。
    pub woken_branch: Option<usize>,
    /// 唤醒命中分支的交付结果：读取为 `(值, ok)`，发送/关闭为 `(Nil, 真/假)`，
    /// 由唤醒路径在登记命中分支时一并写入，重入后直接作为 goSelect 的返回三元组。
    pub woken_outcome: Option<(Object, bool)>,
}

/// 阻塞原生挂起后的恢复点：恢复指令偏移 + 唤醒时的交付。
#[derive(Debug, Clone)]
pub struct PendingResume {
    /// 挂起的 `CallNative` 指令（含操作数）之后的下一条指令偏移。
    pub resume_ip: usize,
    /// 正常交付：恢复时压入值栈的结果（多返回值已按 push_call_result 约定打成元组）。
    pub value: Option<Object>,
    /// 错误交付：恢复时改为抛出的错误对象（等待的任务以未恢复错误结束时使用）。
    pub error: Option<Object>,
}

impl Fiber {
    /// 用一个已建好入口帧的初始执行态构造 fiber（状态置为就绪）。
    pub fn new(
        frames: Vec<Frame>,
        stack: Vec<Object>,
        slots: Vec<Object>,
        marks: Vec<usize>,
    ) -> Self {
        Fiber {
            state: FiberState::Ready,
            frames,
            stack,
            slots,
            marks,
            pending_throw: None,
            drive_floor: 0,
            result: None,
            error: None,
            resume: None,
            wait_all: None,
            select: None,
        }
    }
}

/// 等待条件：挂起的 fiber 在等什么，供唤醒时配对。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitCause {
    /// 等待从指定管道句柄读取。
    Recv(u64),
    /// 等待向指定管道发送（值由发送方在握手时另存，见 Scheduler 注释）。
    Send(u64),
    /// 等待指定任务 fiber 结束（单任务 `等待`：唤醒时由 finisher 交付该任务的结果/错误）。
    Task(u64),
    /// 任务组 `等待全部` 挂起：仅作为「重新扫描」信号唤醒，唤醒不做任何值栈交付，
    /// 由 goTaskWaitAll 重入后自行重新扫描并在全部终结时压入唯一一个汇聚结果。
    TaskGroup(u64),
    /// `选择` 挂起：一个 select fiber 同时登记到多个通道（每个通道的 waiter 表里各有
    /// 其 id），任一通道可操作即唤醒；唤醒后由 goSelect 重入重扫，并撤销其余通道登记。
    /// 参数仅用于诊断，实际多路登记保存在各 ChanInner 的 waiter 队列中。
    Select,
}

/// 一个挂起登记：fiber 句柄 id + 等待条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waiter {
    pub fiber_id: u64,
    pub cause: WaitCause,
}

/// 管道一次非阻塞读取的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryRecv {
    /// 成功取到一个值（调用方据此从缓冲弹出）。
    Value,
    /// 管道已关闭且缓冲耗尽：读取不挂起，返回 `(零值, 假)` 二元组。
    Closed,
    /// 暂时无值且未关闭：读取方需挂起等待。
    Pending,
}

/// 管道一次非阻塞发送的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrySend {
    /// 可立即发送（有缓冲且未满，入队即可）。
    Enqueued,
    /// 缓冲已满（无缓冲管道则恒满）：发送方需挂起等待读取方握手。
    Full,
    /// 管道已关闭：发送属编程错误，按规范错误上报而非挂起。
    Closed,
}

/// 管道的真实状态。句柄只持有 id，本结构存于调度器资源表。
///
/// 等待登记保存等待方协程的句柄 id（`Resource::Fiber` 的键），FIFO 排列以保证
/// 确定性唤醒：先等待者先被满足。
pub struct ChanInner {
    /// 有界缓冲；无缓冲管道容量为 0，不经过缓冲直接握手。
    buffer: VecDeque<Object>,
    /// 缓冲容量；`None` 表示无界管道（阶段 A 凡语 API 暂只暴露有界/无缓冲）。
    capacity: Option<usize>,
    /// 关闭标志：关闭后发送报错、读取耗尽缓冲返回关闭态。
    closed: bool,
    /// 等待读取的协程句柄 id，按等待先后 FIFO。
    recv_waiters: VecDeque<u64>,
    /// 等待发送的协程，按等待先后 FIFO；每项带该协程暂存的待发送值。
    ///
    /// 值随等待登记存在通道侧（而非发送 fiber 的私有态），因为发送 fiber 挂起后其
    /// 执行态会被换出 VM，读取 fiber 在自己的执行上下文里无法访问它的私有字段。
    send_waiters: VecDeque<(u64, Object)>,
}

impl ChanInner {
    /// 创建指定容量的管道：`capacity == 0` 为无缓冲管道，靠收发配对握手。
    pub fn new(capacity: usize) -> Self {
        ChanInner {
            buffer: VecDeque::with_capacity(capacity),
            capacity: Some(capacity),
            closed: false,
            recv_waiters: VecDeque::new(),
            send_waiters: VecDeque::new(),
        }
    }

    /// 创建无界管道（预留：阶段 A 凡语表层暂不暴露，保持数据层能力完整）。
    pub fn unbounded() -> Self {
        ChanInner {
            buffer: VecDeque::new(),
            capacity: None,
            closed: false,
            recv_waiters: VecDeque::new(),
            send_waiters: VecDeque::new(),
        }
    }

    /// 缓冲中当前待读取的值数量。
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// 缓冲是否为空。
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// 管道容量；无界管道返回 `None`。
    pub fn capacity(&self) -> Option<usize> {
        self.capacity
    }

    /// 是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// 等待读取的协程数。
    pub fn recv_waiter_count(&self) -> usize {
        self.recv_waiters.len()
    }

    /// 等待发送的协程数。
    pub fn send_waiter_count(&self) -> usize {
        self.send_waiters.len()
    }

    /// 非阻塞尝试发送：返回能否立即入队/是否已关闭；本方法只判定不改缓冲，
    /// 入队动作由 [`ChanInner::push`] 在判定为可发送后执行，保证判定与变更同处一层。
    pub fn try_send(&self) -> TrySend {
        if self.closed {
            return TrySend::Closed;
        }
        match self.capacity {
            // 无缓冲：只有存在等待中的读取方才能立即握手，否则发送方挂起。
            Some(0) => {
                if self.recv_waiters.is_empty() {
                    TrySend::Full
                } else {
                    TrySend::Enqueued
                }
            }
            Some(cap) => {
                if self.buffer.len() >= cap {
                    TrySend::Full
                } else {
                    TrySend::Enqueued
                }
            }
            // 无界管道总能入队。
            None => TrySend::Enqueued,
        }
    }

    /// 非阻塞尝试读取：有缓冲值可取、关闭耗尽、或需挂起三态；弹出由 [`ChanInner::pop`] 执行。
    pub fn try_recv(&self) -> TryRecv {
        if !self.buffer.is_empty() {
            TryRecv::Value
        } else if self.closed {
            TryRecv::Closed
        } else {
            TryRecv::Pending
        }
    }

    /// 把值压入缓冲（调用方须已通过 [`ChanInner::try_send`] 判定为可入队）。
    pub fn push(&mut self, value: Object) {
        self.buffer.push_back(value);
    }

    /// 弹出缓冲队首值（调用方须已通过 [`ChanInner::try_recv`] 判定为有值）。
    pub fn pop(&mut self) -> Option<Object> {
        self.buffer.pop_front()
    }

    /// 登记一个等待读取的协程句柄 id（去重：同一协程不重复排队）。
    pub fn add_recv_waiter(&mut self, fiber_id: u64) {
        if !self.recv_waiters.contains(&fiber_id) {
            self.recv_waiters.push_back(fiber_id);
        }
    }

    /// 登记一个等待发送的协程及其待发送值（按 id 去重）。
    pub fn add_send_waiter(&mut self, fiber_id: u64, value: Object) {
        if !self.send_waiters.iter().any(|(id, _)| *id == fiber_id) {
            self.send_waiters.push_back((fiber_id, value));
        }
    }

    /// 取出最早等待读取的协程句柄 id（FIFO 唤醒）。
    pub fn take_recv_waiter(&mut self) -> Option<u64> {
        self.recv_waiters.pop_front()
    }

    /// 取出最早等待发送的协程及其暂存值（FIFO 唤醒）。
    pub fn take_send_waiter(&mut self) -> Option<(u64, Object)> {
        self.send_waiters.pop_front()
    }

    /// 取消登记某个等待方（协程被 `选择`/超时等其它路径唤醒时调用），收发两侧都移除。
    pub fn remove_waiter(&mut self, fiber_id: u64) {
        self.recv_waiters.retain(|id| *id != fiber_id);
        self.send_waiters.retain(|(id, _)| *id != fiber_id);
    }

    /// 关闭管道：重复关闭返回错误以对标 Go 的 close-on-closed panic；关闭后不再接受发送。
    pub fn close(&mut self) -> Result<(), String> {
        if self.closed {
            return Err("管道已关闭，不能重复关闭".to_string());
        }
        self.closed = true;
        Ok(())
    }
}

/// 调度器按句柄 id 登记的真实资源。
///
/// 阶段 A 单线程：管道与协程 fiber 都挂载在线程私有的资源表上，跨线程只传值不传资源。
pub enum Resource {
    /// 管道真实状态。
    Chan(ChanInner),
    /// 协程 fiber 的完整执行态。
    ///
    /// 装箱持有：Fiber 携带帧/栈/槽等大体积 Vec，明显大于管道变体；装箱让 `Resource`
    /// 本身保持指针大小，避免枚举按最大变体整体扩容（clippy large_enum_variant），
    /// 也让资源表里每个句柄位的内存占用稳定。阶段 A 单线程，`Box` 不引入 Send/Sync 约束。
    Fiber(Box<Fiber>),
}

impl Resource {
    /// 以可变借用取出管道；句柄种类不符返回规范错误而非 panic。
    pub fn as_channel_mut(&mut self) -> Result<&mut ChanInner, String> {
        match self {
            Resource::Chan(ch) => Ok(ch),
            Resource::Fiber(_) => Err("句柄指向的是任务而非管道".to_string()),
        }
    }

    /// 以共享借用取出管道。
    pub fn as_channel(&self) -> Result<&ChanInner, String> {
        match self {
            Resource::Chan(ch) => Ok(ch),
            Resource::Fiber(_) => Err("句柄指向的是任务而非管道".to_string()),
        }
    }

    /// 以可变借用取出 fiber；句柄种类不符返回规范错误。
    pub fn as_fiber_mut(&mut self) -> Result<&mut Fiber, String> {
        match self {
            Resource::Fiber(f) => Ok(f.as_mut()),
            Resource::Chan(_) => Err("句柄指向的是管道而非任务".to_string()),
        }
    }
}

/// 从资源位取出 Fiber 所有权，原位留下一个空 Fiber 占位（调用方随后会写回真实状态）。
///
/// 仅用于调度器在 VM 与资源表之间交换执行态；占位 Fiber 不会被调度，因其句柄 id
/// 不在就绪/等待队列中。入参为装箱 fiber，返回拆箱后的真实态，原位重新装入空占位。
pub fn take_fiber(f: &mut Box<Fiber>) -> Fiber {
    std::mem::replace(
        f.as_mut(),
        Fiber::new(Vec::new(), Vec::new(), Vec::new(), Vec::new()),
    )
}

/// 句柄 id → 真实资源的登记表，线程私有（不实现 Send/Sync）。
///
/// 这是阶段 B「数据区私有」的落点：每个 VM/worker 各持一张表，跨线程只传值不传资源。
#[derive(Default)]
pub struct ResourceTable {
    resources: HashMap<u64, Resource>,
}

impl ResourceTable {
    /// 创建空资源表。
    pub fn new() -> Self {
        ResourceTable {
            resources: HashMap::new(),
        }
    }

    /// 登记一个新管道，返回其句柄 id（id 由 object 层的句柄分配，这里只做挂载）。
    pub fn insert_channel(&mut self, id: u64, chan: ChanInner) {
        self.resources.insert(id, Resource::Chan(chan));
    }

    /// 登记一个协程 fiber（其完整执行态随资源挂载，按句柄 id 取用）。
    pub fn insert_fiber(&mut self, id: u64, fiber: Fiber) {
        self.resources.insert(id, Resource::Fiber(Box::new(fiber)));
    }

    /// 可变借用某 id 的资源；id 未登记返回错误。
    pub fn get_mut(&mut self, id: u64) -> Result<&mut Resource, String> {
        self.resources
            .get_mut(&id)
            .ok_or_else(|| format!("句柄 #{id} 未登记或已释放"))
    }

    /// 共享借用某 id 的资源。
    pub fn get(&self, id: u64) -> Result<&Resource, String> {
        self.resources
            .get(&id)
            .ok_or_else(|| format!("句柄 #{id} 未登记或已释放"))
    }

    /// 该 fiber 是否正以 `选择` 多路等待挂起（其 select_state 仍在）。
    ///
    /// 通道唤醒据此分流：select fiber 走信号唤醒（重入重扫，不做值交付），
    /// 普通单通道等待者走值/错误交付。
    pub fn is_select_waiter(&self, fiber_id: u64) -> bool {
        matches!(
            self.resources.get(&fiber_id),
            Some(Resource::Fiber(f)) if f.select.is_some()
        )
    }

    /// 取出并移除某 id 的资源（显式释放/任务终结回收）。
    pub fn remove(&mut self, id: u64) -> Option<Resource> {
        self.resources.remove(&id)
    }

    /// 当前登记的资源数量。
    pub fn len(&self) -> usize {
        self.resources.len()
    }

    /// 是否登记了指定 id。
    pub fn contains(&self, id: u64) -> bool {
        self.resources.contains_key(&id)
    }

    /// 资源表是否为空。
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }

    /// 清空全部资源（测试运行器逐用例回收管道/派生 fiber 句柄，避免跨用例泄漏）。
    pub fn clear(&mut self) {
        self.resources.clear();
    }
}

/// 单线程协作式调度器：管理就绪队列、等待集与当前 fiber，提供确定性 FIFO 调度。
///
/// 真实 fiber/管道仍登记在 VM 的 [`ResourceTable`]；本结构只保存**句柄 id** 的
/// 调度次序与等待条件，不持有可变执行态，避免与 VM 的借用冲突（design D1/D5：
/// Scheduler 置 VM 侧，Runtime 只存句柄值）。
#[derive(Default)]
pub struct Scheduler {
    /// 就绪 fiber 句柄 id，严格 FIFO → 调度确定性。
    ready: VecDeque<u64>,
    /// 挂起 fiber 及其等待条件。
    waiting: Vec<Waiter>,
    /// 当前正在 VM 上运行的 fiber 句柄 id；主模块执行为 None。
    current: Option<u64>,
}

impl Scheduler {
    pub fn new() -> Self {
        Scheduler::default()
    }

    /// 把一个新建/被唤醒的 fiber 入就绪队尾。
    pub fn enqueue_ready(&mut self, fiber_id: u64) {
        self.ready.push_back(fiber_id);
    }

    /// 取出队首就绪 fiber（FIFO）。
    pub fn pop_ready(&mut self) -> Option<u64> {
        self.ready.pop_front()
    }

    /// 当前运行 fiber 句柄 id。
    pub fn current(&self) -> Option<u64> {
        self.current
    }

    /// 标记开始运行某 fiber。
    pub fn set_current(&mut self, fiber_id: u64) {
        self.current = Some(fiber_id);
    }

    /// 切回主模块执行（无当前 fiber）。
    pub fn clear_current(&mut self) {
        self.current = None;
    }

    /// 清空就绪队列、等待集与当前 fiber（测试运行器逐用例隔离调度状态用）。
    ///
    /// 测试函数经 `invoke_zero_arg` 以主 fiber 身份跑事件循环，用例结束后派生 fiber
    /// 与管道句柄仍可能残留在资源表；这里只复位调度次序，资源表由 VM 侧单独清空。
    pub fn reset_scheduling(&mut self) {
        self.ready.clear();
        self.waiting.clear();
        self.current = None;
    }

    /// 登记一个挂起 fiber 及其等待条件。
    pub fn add_waiting(&mut self, fiber_id: u64, cause: WaitCause) {
        // 同一 fiber 重新挂起前应先移除旧登记，这里去重保证不重复。
        self.waiting.retain(|w| w.fiber_id != fiber_id);
        self.waiting.push(Waiter { fiber_id, cause });
    }

    /// 取消某 fiber 的等待登记（被唤醒或选择走了其它分支时）。
    pub fn remove_waiting(&mut self, fiber_id: u64) {
        self.waiting.retain(|w| w.fiber_id != fiber_id);
    }

    /// 取出并移除第一个满足条件的等待 fiber（FIFO 确定性唤醒）。
    pub fn take_waiter(&mut self, cause: WaitCause) -> Option<u64> {
        let pos = self.waiting.iter().position(|w| w.cause == cause)?;
        let id = self.waiting[pos].fiber_id;
        self.waiting.remove(pos);
        Some(id)
    }

    /// 是否还有待调度的 fiber（就绪或挂起）。
    pub fn has_pending(&self) -> bool {
        !self.ready.is_empty() || !self.waiting.is_empty()
    }

    /// 死锁判定：就绪队列空但仍有 fiber 在等待 → 全部协程均阻塞。
    pub fn is_deadlocked(&self) -> bool {
        self.ready.is_empty() && !self.waiting.is_empty()
    }

    /// 当前等待集中的 fiber 数（诊断用）。
    pub fn waiting_count(&self) -> usize {
        self.waiting.len()
    }

    /// 就绪队列长度（测试用）。
    pub fn ready_len(&self) -> usize {
        self.ready.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 有界管道容量内发送立即入队() {
        let mut ch = ChanInner::new(2);
        assert_eq!(ch.capacity(), Some(2));
        assert!(ch.is_empty());
        assert_eq!(ch.try_send(), TrySend::Enqueued);
        ch.push(Object::Nil);
        assert_eq!(ch.try_send(), TrySend::Enqueued);
        ch.push(Object::Nil);
        assert_eq!(ch.len(), 2);
        // 满后再发送需挂起。
        assert_eq!(ch.try_send(), TrySend::Full);
    }

    #[test]
    fn 有界管道读取空则挂起有值则弹出() {
        let mut ch = ChanInner::new(1);
        assert_eq!(ch.try_recv(), TryRecv::Pending);
        ch.push(Object::Bool(true));
        assert_eq!(ch.try_recv(), TryRecv::Value);
        assert!(matches!(ch.pop(), Some(Object::Bool(true))));
        assert_eq!(ch.try_recv(), TryRecv::Pending);
    }

    #[test]
    fn 无缓冲管道无读取方时发送挂起() {
        let mut ch = ChanInner::new(0);
        assert_eq!(ch.capacity(), Some(0));
        assert_eq!(ch.try_send(), TrySend::Full);
        // 有读取方等待后即可握手。
        ch.add_recv_waiter(7);
        assert_eq!(ch.try_send(), TrySend::Enqueued);
        assert_eq!(ch.take_recv_waiter(), Some(7));
    }

    #[test]
    fn 关闭后发送报错读取耗尽返回关闭态() {
        let mut ch = ChanInner::new(1);
        ch.push(Object::Int(1));
        ch.close().unwrap();
        assert!(ch.is_closed());
        // 关闭后发送是错误而非挂起。
        assert_eq!(ch.try_send(), TrySend::Closed);
        // 缓冲仍可取。
        assert_eq!(ch.try_recv(), TryRecv::Value);
        ch.pop();
        // 耗尽后读取给关闭态、不挂起。
        assert_eq!(ch.try_recv(), TryRecv::Closed);
        // 重复关闭报错。
        assert!(ch.close().is_err());
    }

    #[test]
    fn 等待登记按fifo唤醒且去重() {
        let mut ch = ChanInner::new(0);
        ch.add_recv_waiter(1);
        ch.add_recv_waiter(1); // 重复登记忽略
        ch.add_recv_waiter(2);
        assert_eq!(ch.recv_waiter_count(), 2);
        assert_eq!(ch.take_recv_waiter(), Some(1));
        assert_eq!(ch.take_recv_waiter(), Some(2));
        assert_eq!(ch.take_recv_waiter(), None);
    }

    #[test]
    fn 取消等待方从收发两侧移除() {
        let mut ch = ChanInner::new(0);
        ch.add_recv_waiter(3);
        ch.add_send_waiter(3, Object::Int(9));
        ch.remove_waiter(3);
        assert_eq!(ch.recv_waiter_count(), 0);
        assert_eq!(ch.send_waiter_count(), 0);
    }

    #[test]
    fn 发送等待携带暂存值并按fifo取出() {
        let mut ch = ChanInner::new(0);
        ch.add_send_waiter(1, Object::Int(10));
        ch.add_send_waiter(1, Object::Int(10)); // 同 id 重复登记忽略
        ch.add_send_waiter(2, Object::Int(20));
        assert_eq!(ch.send_waiter_count(), 2);
        assert_eq!(ch.take_send_waiter(), Some((1, Object::Int(10))));
        assert_eq!(ch.take_send_waiter(), Some((2, Object::Int(20))));
        assert_eq!(ch.take_send_waiter(), None);
    }

    #[test]
    fn 资源表按id挂载并做种类校验() {
        let mut table = ResourceTable::new();
        table.insert_channel(10, ChanInner::new(1));
        table.insert_fiber(20, Fiber::new(vec![], vec![], vec![], vec![]));
        assert_eq!(table.len(), 2);
        assert!(table.get(10).unwrap().as_channel().is_ok());
        // fiber 句柄按管道取用时给规范错误。
        assert!(table.get_mut(20).unwrap().as_channel_mut().is_err());
        // 未登记 id 报错而非 panic。
        assert!(table.get(99).is_err());
        assert!(table.remove(10).is_some());
        assert_eq!(table.len(), 1);
    }
}
