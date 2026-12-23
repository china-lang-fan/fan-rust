//! 读改写（复合赋值、自增自减）的共享字节码降级辅助。
//!
//! 仅服务 AST 直降与 HIR 后端。字段/下标目标先把地址保存在编译器合成的
//! 局部槽中，随后读取和写回都复用这些槽，避免重复求值目标表达式。
//! 这些名字只进入临时子作用域，不会出现在模块根 `top_slots` 中。

use crate::chunk::ChunkBuilder;
use crate::compiler::scope::ScopeTracker;
use crate::opcode::Opcode;

const OBJECT_SLOT: &str = "$rmw_object";
const CONTAINER_SLOT: &str = "$rmw_container";
const INDEX_SLOT: &str = "$rmw_index";
const OLD_SLOT: &str = "$rmw_old";
const NEW_SLOT: &str = "$rmw_new";

/// 已保存的目标地址。Member 只有 object；Index 按 container、index 排列。
#[derive(Clone, Copy)]
pub(crate) enum AddressSlots {
    Member { object: u16 },
    Index { container: u16, index: u16 },
}

impl AddressSlots {
    /// 在已压入的临时子作用域中分配地址槽。
    ///
    /// Index 必须先分配 container、再分配 index；AST/HIR 共用此次序。
    pub(crate) fn allocate(scope: &mut ScopeTracker, is_index: bool) -> Self {
        if is_index {
            let container = scope.declare(CONTAINER_SLOT);
            let index = scope.declare(INDEX_SLOT);
            Self::Index { container, index }
        } else {
            let object = scope.declare(OBJECT_SLOT);
            Self::Member { object }
        }
    }

    /// 重新压入保存的地址，供 Get/Set 使用。
    fn emit_address(&self, builder: &mut ChunkBuilder) {
        match self {
            Self::Member { object } => {
                builder.emit(Opcode::LoadLocal(*object));
            }
            Self::Index { container, index } => {
                builder.emit(Opcode::LoadLocal(*container));
                builder.emit(Opcode::LoadLocal(*index));
            }
        }
    }

    /// 从已保存地址读取当前值。
    pub(crate) fn emit_get(&self, builder: &mut ChunkBuilder, member_name: Option<u16>) {
        self.emit_address(builder);
        match self {
            Self::Member { .. } => {
                let name = member_name.expect("Member 地址必须提供字段名常量");
                builder.emit(Opcode::GetMember(name));
            }
            Self::Index { .. } => {
                debug_assert!(member_name.is_none());
                builder.emit(Opcode::GetIndex);
            }
        }
    }

    /// 把 `value_slot` 中的新值写回已保存地址。
    pub(crate) fn emit_set(
        &self,
        builder: &mut ChunkBuilder,
        value_slot: u16,
        member_name: Option<u16>,
    ) {
        self.emit_address(builder);
        builder.emit(Opcode::LoadLocal(value_slot));
        match self {
            Self::Member { .. } => {
                let name = member_name.expect("Member 地址必须提供字段名常量");
                builder.emit(Opcode::SetMember(name));
            }
            Self::Index { .. } => {
                debug_assert!(member_name.is_none());
                builder.emit(Opcode::SetIndex);
            }
        }
    }
}

pub(crate) fn allocate_old(scope: &mut ScopeTracker) -> u16 {
    scope.declare(OLD_SLOT)
}

pub(crate) fn allocate_new(scope: &mut ScopeTracker) -> u16 {
    scope.declare(NEW_SLOT)
}
