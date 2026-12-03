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
    /// 等待发送的协程句柄 id，按等待先后 FIFO。
    send_waiters: VecDeque<u64>,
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

    /// 登记一个等待发送的协程句柄 id（去重）。
    pub fn add_send_waiter(&mut self, fiber_id: u64) {
        if !self.send_waiters.contains(&fiber_id) {
            self.send_waiters.push_back(fiber_id);
        }
    }

    /// 取出最早等待读取的协程句柄 id（FIFO 唤醒）。
    pub fn take_recv_waiter(&mut self) -> Option<u64> {
        self.recv_waiters.pop_front()
    }

    /// 取出最早等待发送的协程句柄 id（FIFO 唤醒）。
    pub fn take_send_waiter(&mut self) -> Option<u64> {
        self.send_waiters.pop_front()
    }

    /// 取消登记某个等待方（协程被 `选择`/超时等其它路径唤醒时调用），收发两侧都移除。
    pub fn remove_waiter(&mut self, fiber_id: u64) {
        self.recv_waiters.retain(|id| *id != fiber_id);
        self.send_waiters.retain(|id| *id != fiber_id);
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
/// 阶段 A 单线程：管道在此完整落地；协程 fiber 的可执行状态在任务组 3 接入，
/// 此处先保留枚举位，使资源表的键空间与分派结构一次定型。
pub enum Resource {
    /// 管道真实状态。
    Chan(ChanInner),
    /// 协程 fiber（任务组 3 补全其帧/栈/结果字段）。
    Fiber,
}

impl Resource {
    /// 以可变借用取出管道；句柄种类不符返回规范错误而非 panic。
    pub fn as_channel_mut(&mut self) -> Result<&mut ChanInner, String> {
        match self {
            Resource::Chan(ch) => Ok(ch),
            Resource::Fiber => Err("句柄指向的是任务而非管道".to_string()),
        }
    }

    /// 以共享借用取出管道。
    pub fn as_channel(&self) -> Result<&ChanInner, String> {
        match self {
            Resource::Chan(ch) => Ok(ch),
            Resource::Fiber => Err("句柄指向的是任务而非管道".to_string()),
        }
    }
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

    /// 预登记一个协程 fiber 占位（任务组 3 替换为完整 Fiber 结构）。
    pub fn insert_fiber(&mut self, id: u64) {
        self.resources.insert(id, Resource::Fiber);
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

    /// 取出并移除某 id 的资源（显式释放/任务终结回收）。
    pub fn remove(&mut self, id: u64) -> Option<Resource> {
        self.resources.remove(&id)
    }

    /// 当前登记的资源数量。
    pub fn len(&self) -> usize {
        self.resources.len()
    }

    /// 资源表是否为空。
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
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
        ch.add_send_waiter(3);
        ch.remove_waiter(3);
        assert_eq!(ch.recv_waiter_count(), 0);
        assert_eq!(ch.send_waiter_count(), 0);
    }

    #[test]
    fn 资源表按id挂载并做种类校验() {
        let mut table = ResourceTable::new();
        table.insert_channel(10, ChanInner::new(1));
        table.insert_fiber(20);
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
