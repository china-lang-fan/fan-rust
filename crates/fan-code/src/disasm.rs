//! 字节码反汇编：把 [`Chunk`] 的指令流解码为可读文本，供调试与测试。

use crate::chunk::Chunk;
use crate::opcode::Opcode;

/// 一条反汇编后的指令（偏移、源码行、文本）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisasmLine {
    pub offset: usize,
    pub line: u32,
    pub text: String,
}

/// 读取 `code[start..]` 开头的完整指令，返回指令与它占用的总字节数。
fn decode_instruction(code: &[u8], start: usize) -> Result<(Opcode, usize), String> {
    let byte = *code
        .get(start)
        .ok_or_else(|| format!("偏移 {start} 处缺少操作码"))?;
    let template =
        Opcode::from_code(byte).ok_or_else(|| format!("偏移 {start} 处存在未知操作码 {byte}"))?;
    let operand_size = template.operand_size();
    let operand = code
        .get(start + 1..start + 1 + operand_size)
        .ok_or_else(|| format!("偏移 {start} 处指令操作数不完整"))?;

    let u16_at = |i: usize| u16::from_le_bytes([operand[i], operand[i + 1]]);
    let u32_at =
        |i: usize| u32::from_le_bytes([operand[i], operand[i + 1], operand[i + 2], operand[i + 3]]);

    let op = match template {
        Opcode::Halt => Opcode::Halt,
        Opcode::Const(_) => Opcode::Const(u16_at(0)),
        Opcode::Pop => Opcode::Pop,
        Opcode::Dup => Opcode::Dup,
        Opcode::LoadLocal(_) => Opcode::LoadLocal(u16_at(0)),
        Opcode::StoreLocal(_) => Opcode::StoreLocal(u16_at(0)),
        Opcode::LoadGlobal(_) => Opcode::LoadGlobal(u16_at(0)),
        Opcode::StoreGlobal(_) => Opcode::StoreGlobal(u16_at(0)),
        Opcode::LoadUpvalue(_) => Opcode::LoadUpvalue(u16_at(0)),
        Opcode::StoreUpvalue(_) => Opcode::StoreUpvalue(u16_at(0)),
        Opcode::Jump(_) => Opcode::Jump(u32_at(0)),
        Opcode::JumpIfFalse(_) => Opcode::JumpIfFalse(u32_at(0)),
        Opcode::JumpIfTrue(_) => Opcode::JumpIfTrue(u32_at(0)),
        Opcode::Call(_) => Opcode::Call(operand[0]),
        Opcode::CallNative(_, _) => Opcode::CallNative(u16_at(0), operand[2]),
        Opcode::Return => Opcode::Return,
        Opcode::MakeClosure(_) => Opcode::MakeClosure(u16_at(0)),
        Opcode::GetMember(_) => Opcode::GetMember(u16_at(0)),
        Opcode::SetMember(_) => Opcode::SetMember(u16_at(0)),
        Opcode::GetIndex => Opcode::GetIndex,
        Opcode::SetIndex => Opcode::SetIndex,
        Opcode::BuildArray(_) => Opcode::BuildArray(u16_at(0)),
        Opcode::BuildDict(_) => Opcode::BuildDict(u16_at(0)),
        Opcode::BuildTuple(_) => Opcode::BuildTuple(u16_at(0)),
        Opcode::MixfixCall(_, _) => Opcode::MixfixCall(u16_at(0), operand[2]),
        Opcode::InvokeMethod(_, _) => Opcode::InvokeMethod(u16_at(0), operand[2]),
        Opcode::Throw => Opcode::Throw,
        Opcode::Recover => Opcode::Recover,
        Opcode::LoadModule(_) => Opcode::LoadModule(u16_at(0)),
        Opcode::BinOp(_) => Opcode::BinOp(u16_at(0)),
        Opcode::UnaryOp(_) => Opcode::UnaryOp(u16_at(0)),
        Opcode::CallIfFunc => Opcode::CallIfFunc,
        Opcode::UnpackTuple(_) => Opcode::UnpackTuple(u16_at(0)),
        Opcode::ArgCount => Opcode::ArgCount,
        Opcode::ForStep(..) => {
            Opcode::ForStep(operand[0], u16_at(1), u16_at(3), u16_at(5), u16_at(7))
        }
        Opcode::GetSlice => Opcode::GetSlice,
        Opcode::ToStr => Opcode::ToStr,
        Opcode::PushMark => Opcode::PushMark,
        Opcode::Spread => Opcode::Spread,
        Opcode::SpreadDict => Opcode::SpreadDict,
        Opcode::BuildArrayMarked => Opcode::BuildArrayMarked,
        Opcode::BuildDictMarked => Opcode::BuildDictMarked,
        Opcode::CallMarked => Opcode::CallMarked,
        Opcode::CallNativeMarked(_) => Opcode::CallNativeMarked(u16_at(0)),
        Opcode::BindClass(_) => Opcode::BindClass(u16_at(0)),
        Opcode::NewInstance(_, _) => Opcode::NewInstance(u16_at(0), operand[2]),
        Opcode::RegisterDefer => Opcode::RegisterDefer,
        Opcode::ReturnLocal(_) => Opcode::ReturnLocal(u16_at(0)),
        Opcode::TypeTest(_) => Opcode::TypeTest(u16_at(0)),
        Opcode::TypeCast(_) => Opcode::TypeCast(u16_at(0)),
        Opcode::NewNamed(_) => Opcode::NewNamed(u16_at(0)),
        Opcode::ApplyTag(..) => Opcode::ApplyTag(u16_at(0), u16_at(2), operand[4]),
        Opcode::ImportNames(..) => Opcode::ImportNames(u16_at(0), u16_at(2)),
        Opcode::Spawn(_) => Opcode::Spawn(operand[0]),
        Opcode::NewInstanceDynamic(_) => Opcode::NewInstanceDynamic(operand[0]),
    };
    Ok((op, 1 + operand_size))
}

/// 反汇编整个代码块。
pub fn disassemble(chunk: &Chunk) -> Result<Vec<DisasmLine>, String> {
    let mut lines = Vec::new();
    let mut offset = 0usize;
    let mut instr_index = 0usize;
    while offset < chunk.code.len() {
        let (op, size) = decode_instruction(&chunk.code, offset)?;
        let line = chunk.lines.get(instr_index).copied().unwrap_or_default();
        lines.push(DisasmLine {
            offset,
            line,
            text: render(&op, chunk),
        });
        offset += size;
        instr_index += 1;
    }
    Ok(lines)
}

/// 渲染单条指令，索引类指令附带常量池内容便于阅读。
fn render(op: &Opcode, chunk: &Chunk) -> String {
    let const_str = |idx: u16| match chunk.constants.get(idx as usize) {
        Some(c) => format!("{c:?}"),
        None => "<越界常量>".to_string(),
    };
    match op {
        Opcode::Const(i) => format!("CONST {i} ；{}", const_str(*i)),
        Opcode::LoadLocal(i) => format!("LOAD_LOCAL {i}"),
        Opcode::StoreLocal(i) => format!("STORE_LOCAL {i}"),
        Opcode::LoadGlobal(i) => format!("LOAD_GLOBAL {i} ；{}", const_str(*i)),
        Opcode::StoreGlobal(i) => format!("STORE_GLOBAL {i} ；{}", const_str(*i)),
        Opcode::LoadUpvalue(i) => format!("LOAD_UPVALUE {i}"),
        Opcode::StoreUpvalue(i) => format!("STORE_UPVALUE {i}"),
        Opcode::Jump(t) => format!("JUMP -> {t}"),
        Opcode::JumpIfFalse(t) => format!("JUMP_IF_FALSE -> {t}"),
        Opcode::JumpIfTrue(t) => format!("JUMP_IF_TRUE -> {t}"),
        Opcode::Call(n) => format!("CALL argc={n}"),
        Opcode::CallNative(i, n) => format!("CALL_NATIVE {i} argc={n} ；{}", const_str(*i)),
        Opcode::MakeClosure(i) => format!("MAKE_CLOSURE fn[{i}]"),
        Opcode::GetMember(i) => format!("GET_MEMBER {i} ；{}", const_str(*i)),
        Opcode::SetMember(i) => format!("SET_MEMBER {i} ；{}", const_str(*i)),
        Opcode::BuildArray(n) => format!("BUILD_ARRAY {n}"),
        Opcode::BuildDict(n) => format!("BUILD_DICT {n}"),
        Opcode::BuildTuple(n) => format!("BUILD_TUPLE {n}"),
        Opcode::MixfixCall(i, n) => format!("MIXFIX_CALL {i} argc={n} ；{}", const_str(*i)),
        Opcode::InvokeMethod(i, n) => format!("INVOKE_METHOD {i} argc={n} ；{}", const_str(*i)),
        Opcode::LoadModule(i) => format!("LOAD_MODULE {i} ；{}", const_str(*i)),
        Opcode::BinOp(i) => format!("BIN_OP {i} ；{}", const_str(*i)),
        Opcode::UnaryOp(i) => format!("UNARY_OP {i} ；{}", const_str(*i)),
        Opcode::CallIfFunc => "CALL_IF_FUNC".to_string(),
        Opcode::UnpackTuple(n) => format!("UNPACK_TUPLE {n}"),
        Opcode::ArgCount => "ARG_COUNT".to_string(),
        Opcode::ForStep(tag, iterable, counter, elem, index_slot) => format!(
            "FOR_STEP tag={tag} iter_slot={iterable} counter_slot={counter} elem_slot={elem} idx_slot={index_slot}"
        ),
        Opcode::GetSlice => "GET_SLICE".to_string(),
        Opcode::ToStr => "TO_STR".to_string(),
        Opcode::PushMark => "PUSH_MARK".to_string(),
        Opcode::Spread => "SPREAD".to_string(),
        Opcode::SpreadDict => "SPREAD_DICT".to_string(),
        Opcode::BuildArrayMarked => "BUILD_ARRAY_MARKED".to_string(),
        Opcode::BuildDictMarked => "BUILD_DICT_MARKED".to_string(),
        Opcode::CallMarked => "CALL_MARKED".to_string(),
        Opcode::CallNativeMarked(i) => format!("CALL_NATIVE_MARKED {i} ；{}", const_str(*i)),
        Opcode::BindClass(i) => format!("BIND_CLASS {i}"),
        Opcode::NewInstance(i, n) => format!("NEW_INSTANCE {i} fields={n}"),
        Opcode::NewInstanceDynamic(n) => format!("NEW_INSTANCE_DYNAMIC fields={n}"),
        Opcode::RegisterDefer => "REGISTER_DEFER".to_string(),
        Opcode::ReturnLocal(i) => format!("RETURN_LOCAL slot={i}"),
        Opcode::TypeTest(i) => format!("TYPE_TEST name_const={i}"),
        Opcode::TypeCast(i) => format!("TYPE_CAST name_const={i}"),
        Opcode::NewNamed(i) => format!("NEW_NAMED name_const={i}"),
        Opcode::ApplyTag(t, slot, argc) => {
            format!("APPLY_TAG tag[{t}] slot={slot} argc={argc}")
        }
        Opcode::ImportNames(path, alias) => {
            format!("IMPORT_NAMES path={} alias={}", const_str(*path), const_str(*alias))
        }
        Opcode::Spawn(argc) => format!("SPAWN argc={argc}"),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkBuilder;

    #[test]
    fn spawn操作码编码解码往返() {
        let mut builder = ChunkBuilder::new();
        builder.emit(Opcode::Spawn(3));
        let chunk = builder.build();
        // 操作码 1 字节 + argc 1 字节。
        assert_eq!(chunk.code.len(), 2);
        assert_eq!(Opcode::Spawn(0).code(), 55);
        let (op, size) = decode_instruction(&chunk.code, 0).unwrap();
        assert_eq!(op, Opcode::Spawn(3));
        assert_eq!(size, 2);
        assert_eq!(op.operand_size(), 1);
    }

    #[test]
    fn spawn反汇编文本含参数个数() {
        assert_eq!(render(&Opcode::Spawn(2), &Chunk::new()), "SPAWN argc=2");
    }

    #[test]
    fn 动态实例化操作码追加在56并可往返() {
        let mut builder = ChunkBuilder::new();
        builder.emit(Opcode::NewInstanceDynamic(3));
        let chunk = builder.build();
        assert_eq!(Opcode::NewInstanceDynamic(0).code(), 56);
        assert_eq!(chunk.code.len(), 2);
        let (op, size) = decode_instruction(&chunk.code, 0).unwrap();
        assert_eq!(op, Opcode::NewInstanceDynamic(3));
        assert_eq!(size, 2);
        assert_eq!(op.operand_size(), 1);
        assert_eq!(render(&op, &chunk), "NEW_INSTANCE_DYNAMIC fields=3");
        assert_eq!(crate::BYTECODE_VERSION, 11);
    }
}
