//! 凡语言字节码：编译期的指令契约、代码块数据、反汇编与产物序列化。
//!
//! 本 crate 处于「源码 → 字节码」一侧，只依赖 Rust 标准库：既不引用 AST，也
//! 不包含任何执行逻辑。运行期的取指-译码-执行由 `fan-vm` 负责，二者通过本
//! crate 定义的 [`ModuleChunk`] 通信。
//!
//! ```text
//! fan-ast → (fan-code 编译) → ModuleChunk → (fan-vm 执行)
//!                  └─ 序列化 → .fanc / .凡码（写入项目 target/）
//! ```

pub mod artifact;
pub mod chunk;
pub mod compile;
pub mod compiler;
pub(crate) mod composite;
pub mod disasm;
pub mod hir_lower;
pub mod opcode;
pub(crate) mod rmw;
pub mod serialize;

pub use artifact::{artifact_path, compiled_extension, is_fan_source};
pub use chunk::{
    Arity, Chunk, ChunkBuilder, ConstValue, FunctionChunk, ModuleChunk, UpvalueDesc,
    BYTECODE_VERSION, MAGIC, MANIFEST_MARKER,
};
pub use compile::{compile_program_for_vm, VmCodegen};
pub use disasm::{disassemble, DisasmLine};
pub use hir_lower::lower_hir;
pub use opcode::Opcode;
pub use serialize::{decode_module, encode_module, CodeResult};

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_module() -> ModuleChunk {
        let mut entry = ChunkBuilder::new();
        entry.set_line(1);
        let idx = entry.add_constant(ConstValue::Int(42));
        entry.emit(Opcode::Const(idx));
        entry.emit(Opcode::Halt);

        let mut fn_body = ChunkBuilder::new();
        fn_body.set_line(3);
        let s = fn_body.add_constant(ConstValue::Str("凡".to_string()));
        fn_body.emit(Opcode::Const(s));
        fn_body.emit(Opcode::Return);

        ModuleChunk {
            entry: entry.build(),
            functions: vec![FunctionChunk {
                name: "加倍".to_string(),
                arity: Arity {
                    fixed: 1,
                    variadic: false,
                    optional: 0,
                },
                params: vec!["数".to_string()],
                param_types: Vec::new(),
                return_types: Vec::new(),
                body: fn_body.build(),
                upvalues: vec![UpvalueDesc {
                    name: "外层".to_string(),
                    from_local: true,
                    index: 0,
                }],
                mixfix: None,
            }],
            exports: vec!["加倍".to_string()],
            imports: vec!["依赖/问候包/库/问候".to_string()],
            classes: Vec::new(),
            methods: Vec::new(),
            interfaces: Vec::new(),
            named_types: Vec::new(),
            tags: Vec::new(),
            native_exports: Vec::new(),
            top_slots: vec![("加倍".to_string(), 0)],
            mixfix_calls: Vec::new(),
        }
    }

    #[test]
    fn 序列化往返保持模块一致() {
        let module = sample_module();
        let bytes = encode_module(&module);
        assert_eq!(&bytes[0..4], &MAGIC);
        let restored = decode_module(&bytes).expect("解码应成功");
        assert_eq!(module, restored);
    }

    #[test]
    fn 拒绝错误魔数与坏版本() {
        let bytes = encode_module(&sample_module());
        assert!(decode_module(&bytes[1..]).is_err());
        let mut bad_version = bytes.clone();
        bad_version[4] = 0xFF;
        bad_version[5] = 0xFF;
        assert!(decode_module(&bad_version).is_err());
    }

    #[test]
    fn 反汇编输出指令与常量() {
        let module = sample_module();
        let lines = disassemble(&module.entry).expect("反汇编应成功");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].offset, 0);
        assert_eq!(lines[0].line, 1);
        assert!(lines[0].text.contains("CONST"));
        assert!(lines[0].text.contains("Int(42)"));
        assert!(lines[1].text.contains("Halt"));
    }

    #[test]
    fn 常量池去重并返回同一索引() {
        let mut b = ChunkBuilder::new();
        let a = b.add_constant(ConstValue::Str("x".to_string()));
        let c = b.add_constant(ConstValue::Str("x".to_string()));
        assert_eq!(a, c);
        assert_eq!(b.build().constants.len(), 1);
    }

    #[test]
    fn 模型原生契约元数据序列化往返() {
        let mut module = sample_module();
        module.classes.push(chunk::ClassChunk {
            name: "用户".to_string(),
            fields: vec!["姓名".to_string(), "年龄".to_string()],
            embeds: vec![],
            native_name: Some("codec.user".to_string()),
            field_aliases: vec![Some("name".to_string()), None],
        });
        let bytes = encode_module(&module);
        let restored = decode_module(&bytes).expect("解码应成功");
        let cls = &restored.classes[0];
        assert_eq!(cls.native_name.as_deref(), Some("codec.user"));
        assert_eq!(cls.field_aliases, vec![Some("name".to_string()), None]);
    }

    #[test]
    fn 分段函数与调用元数据序列化往返() {
        let mut module = sample_module();
        module.functions[0].mixfix = Some(chunk::MixfixChunk {
            root: "在".to_string(),
            segments: vec!["在".to_string(), "上加秒".to_string()],
            connectors: vec![String::new(), String::new()],
            group_sizes: vec![1, 1],
            signature: "在(整数)上加秒(整数)".to_string(),
        });
        module.mixfix_calls.push(chunk::MixfixChunk {
            root: "在".to_string(),
            segments: vec!["在".to_string(), "上加秒".to_string()],
            connectors: vec![String::new(), String::new()],
            group_sizes: vec![1, 1],
            signature: String::new(),
        });
        let bytes = encode_module(&module);
        let restored = decode_module(&bytes).expect("解码应成功");
        assert_eq!(module, restored);
        assert_eq!(
            restored.functions[0]
                .mixfix
                .as_ref()
                .map(|m| m.signature.as_str()),
            Some("在(整数)上加秒(整数)")
        );
        assert_eq!(restored.mixfix_calls.len(), 1);
        assert_eq!(restored.mixfix_calls[0].root, "在");
    }
}
