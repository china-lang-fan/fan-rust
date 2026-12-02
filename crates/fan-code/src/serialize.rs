//! 字节码产物的二进制读写（零第三方依赖）。
//!
//! 编码采用小端序与长度前缀：所有可变长集合先写 `u32` 长度再写元素，字符串按
//! UTF-8 编码。文件整体布局为 [`MAGIC`] + 版本号 + [`ModuleChunk`]。版本不符或
//! 魔数错误时拒绝加载，由上层回退到源码重新编译。

use crate::chunk::{
    Arity, Chunk, ClassChunk, ConstValue, FunctionChunk, InterfaceChunk, InterfaceMethodChunk,
    MethodChunk, MixfixChunk, ModuleChunk, NamedTypeChunk, TagChunk, UpvalueDesc, BYTECODE_VERSION,
    MAGIC,
};

/// 序列化错误。
pub type CodeResult<T> = Result<T, String>;

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Writer { buf: Vec::new() }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn i64(&mut self, v: i64) {
        self.u64(v as u64);
    }

    fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn bool(&mut self, v: bool) {
        self.u8(v as u8);
    }

    fn string(&mut self, s: &str) {
        let bytes = s.as_bytes();
        self.u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
    }

    fn bytes(&mut self, data: &[u8]) {
        self.u32(data.len() as u32);
        self.buf.extend_from_slice(data);
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }

    fn take(&mut self, n: usize) -> CodeResult<&'a [u8]> {
        if self.pos + n > self.data.len() {
            return Err("字节码数据意外结束".to_string());
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn u8(&mut self) -> CodeResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> CodeResult<u16> {
        let mut raw = [0u8; 2];
        raw.copy_from_slice(self.take(2)?);
        Ok(u16::from_le_bytes(raw))
    }

    fn u32(&mut self) -> CodeResult<u32> {
        let mut raw = [0u8; 4];
        raw.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(raw))
    }

    fn u64(&mut self) -> CodeResult<u64> {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(raw))
    }

    fn i64(&mut self) -> CodeResult<i64> {
        Ok(self.u64()? as i64)
    }

    fn f64(&mut self) -> CodeResult<f64> {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(self.take(8)?);
        Ok(f64::from_le_bytes(raw))
    }

    fn bool(&mut self) -> CodeResult<bool> {
        Ok(self.u8()? != 0)
    }

    fn string(&mut self) -> CodeResult<String> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(|s| s.to_string())
            .map_err(|e| format!("字符串编码非法：{e}"))
    }

    fn bytes(&mut self) -> CodeResult<Vec<u8>> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
}

impl ConstValue {
    fn write(&self, w: &mut Writer) {
        match self {
            ConstValue::Nil => w.u8(0),
            ConstValue::Bool(b) => {
                w.u8(1);
                w.bool(*b);
            }
            ConstValue::Int(i) => {
                w.u8(2);
                w.i64(*i);
            }
            ConstValue::Float(f) => {
                w.u8(3);
                w.f64(*f);
            }
            ConstValue::Byte(b) => {
                w.u8(4);
                w.u8(*b);
            }
            ConstValue::Char(c) => {
                w.u8(5);
                w.u32(*c as u32);
            }
            ConstValue::Str(s) => {
                w.u8(6);
                w.string(s);
            }
        }
    }

    fn read(r: &mut Reader) -> CodeResult<ConstValue> {
        let tag = r.u8()?;
        Ok(match tag {
            0 => ConstValue::Nil,
            1 => ConstValue::Bool(r.bool()?),
            2 => ConstValue::Int(r.i64()?),
            3 => ConstValue::Float(r.f64()?),
            4 => ConstValue::Byte(r.u8()?),
            5 => {
                let code = r.u32()?;
                let c = char::from_u32(code).ok_or_else(|| format!("非法字符码点：{code}"))?;
                ConstValue::Char(c)
            }
            6 => ConstValue::Str(r.string()?),
            other => return Err(format!("未知常量类型标记：{other}")),
        })
    }
}

impl Chunk {
    fn write(&self, w: &mut Writer) {
        w.bytes(&self.code);
        w.u32(self.constants.len() as u32);
        for c in &self.constants {
            c.write(w);
        }
        w.u32(self.lines.len() as u32);
        for line in &self.lines {
            w.u32(*line);
        }
    }

    fn read(r: &mut Reader) -> CodeResult<Chunk> {
        let code = r.bytes()?;
        let const_len = r.u32()? as usize;
        let mut constants = Vec::with_capacity(const_len);
        for _ in 0..const_len {
            constants.push(ConstValue::read(r)?);
        }
        let line_len = r.u32()? as usize;
        let mut lines = Vec::with_capacity(line_len);
        for _ in 0..line_len {
            lines.push(r.u32()?);
        }
        Ok(Chunk {
            code,
            constants,
            lines,
        })
    }
}

impl Arity {
    fn write(&self, w: &mut Writer) {
        w.u64(self.fixed as u64);
        w.bool(self.variadic);
        w.u64(self.optional as u64);
    }

    fn read(r: &mut Reader) -> CodeResult<Arity> {
        Ok(Arity {
            fixed: r.u64()? as usize,
            variadic: r.bool()?,
            optional: r.u64()? as usize,
        })
    }
}

impl UpvalueDesc {
    fn write(&self, w: &mut Writer) {
        w.string(&self.name);
        w.bool(self.from_local);
        w.u16(self.index);
    }

    fn read(r: &mut Reader) -> CodeResult<UpvalueDesc> {
        Ok(UpvalueDesc {
            name: r.string()?,
            from_local: r.bool()?,
            index: r.u16()?,
        })
    }
}

impl FunctionChunk {
    fn write(&self, w: &mut Writer) {
        w.string(&self.name);
        self.arity.write(w);
        w.u32(self.params.len() as u32);
        for p in &self.params {
            w.string(p);
        }
        write_string_list(w, &self.param_types);
        write_string_list(w, &self.return_types);
        self.body.write(w);
        w.u32(self.upvalues.len() as u32);
        for u in &self.upvalues {
            u.write(w);
        }
        match &self.mixfix {
            Some(m) => {
                w.bool(true);
                m.write(w);
            }
            None => w.bool(false),
        }
    }

    fn read(r: &mut Reader) -> CodeResult<FunctionChunk> {
        let name = r.string()?;
        let arity = Arity::read(r)?;
        let param_len = r.u32()? as usize;
        let mut params = Vec::with_capacity(param_len);
        for _ in 0..param_len {
            params.push(r.string()?);
        }
        let param_types = read_string_list(r)?;
        let return_types = read_string_list(r)?;
        let body = Chunk::read(r)?;
        let up_len = r.u32()? as usize;
        let mut upvalues = Vec::with_capacity(up_len);
        for _ in 0..up_len {
            upvalues.push(UpvalueDesc::read(r)?);
        }
        let mixfix = if r.bool()? {
            Some(MixfixChunk::read(r)?)
        } else {
            None
        };
        Ok(FunctionChunk {
            name,
            arity,
            params,
            param_types,
            return_types,
            body,
            upvalues,
            mixfix,
        })
    }
}

impl MixfixChunk {
    fn write(&self, w: &mut Writer) {
        w.string(&self.root);
        write_string_list(w, &self.segments);
        write_string_list(w, &self.connectors);
        w.u32(self.group_sizes.len() as u32);
        for g in &self.group_sizes {
            w.u32(*g as u32);
        }
        w.string(&self.signature);
    }

    fn read(r: &mut Reader) -> CodeResult<MixfixChunk> {
        let root = r.string()?;
        let segments = read_string_list(r)?;
        let connectors = read_string_list(r)?;
        let size_len = r.u32()? as usize;
        let mut group_sizes = Vec::with_capacity(size_len);
        for _ in 0..size_len {
            group_sizes.push(r.u32()? as usize);
        }
        let signature = r.string()?;
        Ok(MixfixChunk {
            root,
            segments,
            connectors,
            group_sizes,
            signature,
        })
    }
}

fn write_string_list(w: &mut Writer, items: &[String]) {
    w.u32(items.len() as u32);
    for item in items {
        w.string(item);
    }
}

fn read_string_list(r: &mut Reader) -> CodeResult<Vec<String>> {
    let len = r.u32()? as usize;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        out.push(r.string()?);
    }
    Ok(out)
}

impl InterfaceMethodChunk {
    fn write(&self, w: &mut Writer) {
        w.string(&self.name);
        write_string_list(w, &self.param_types);
        write_string_list(w, &self.return_types);
    }

    fn read(r: &mut Reader) -> CodeResult<InterfaceMethodChunk> {
        Ok(InterfaceMethodChunk {
            name: r.string()?,
            param_types: read_string_list(r)?,
            return_types: read_string_list(r)?,
        })
    }
}

impl InterfaceChunk {
    fn write(&self, w: &mut Writer) {
        w.string(&self.name);
        write_string_list(w, &self.embeds);
        w.u32(self.methods.len() as u32);
        for m in &self.methods {
            m.write(w);
        }
    }

    fn read(r: &mut Reader) -> CodeResult<InterfaceChunk> {
        let name = r.string()?;
        let embeds = read_string_list(r)?;
        let method_len = r.u32()? as usize;
        let mut methods = Vec::with_capacity(method_len);
        for _ in 0..method_len {
            methods.push(InterfaceMethodChunk::read(r)?);
        }
        Ok(InterfaceChunk {
            name,
            embeds,
            methods,
        })
    }
}

impl NamedTypeChunk {
    fn write(&self, w: &mut Writer) {
        w.string(&self.name);
        write_string_list(w, &self.base_members);
        w.bool(self.is_union);
    }

    fn read(r: &mut Reader) -> CodeResult<NamedTypeChunk> {
        Ok(NamedTypeChunk {
            name: r.string()?,
            base_members: read_string_list(r)?,
            is_union: r.bool()?,
        })
    }
}

impl TagChunk {
    fn write(&self, w: &mut Writer) {
        w.string(&self.name);
        write_string_list(w, &self.named_names);
        w.bool(self.has_positional);
    }

    fn read(r: &mut Reader) -> CodeResult<TagChunk> {
        Ok(TagChunk {
            name: r.string()?,
            named_names: read_string_list(r)?,
            has_positional: r.bool()?,
        })
    }
}

impl ClassChunk {
    fn write(&self, w: &mut Writer) {
        w.string(&self.name);
        w.u32(self.fields.len() as u32);
        for f in &self.fields {
            w.string(f);
        }
        w.u32(self.embeds.len() as u32);
        for e in &self.embeds {
            w.string(e);
        }
        // 追加字段（旧版本无此段，由 BYTECODE_VERSION 拒绝旧产物保证安全）。
        match &self.native_name {
            Some(name) => {
                w.u8(1);
                w.string(name);
            }
            None => w.u8(0),
        }
        w.u32(self.field_aliases.len() as u32);
        for alias in &self.field_aliases {
            match alias {
                Some(a) => {
                    w.u8(1);
                    w.string(a);
                }
                None => w.u8(0),
            }
        }
    }

    fn read(r: &mut Reader) -> CodeResult<ClassChunk> {
        let name = r.string()?;
        let field_len = r.u32()? as usize;
        let mut fields = Vec::with_capacity(field_len);
        for _ in 0..field_len {
            fields.push(r.string()?);
        }
        let embed_len = r.u32()? as usize;
        let mut embeds = Vec::with_capacity(embed_len);
        for _ in 0..embed_len {
            embeds.push(r.string()?);
        }
        let native_name = if r.u8()? == 1 {
            Some(r.string()?)
        } else {
            None
        };
        let alias_len = r.u32()? as usize;
        let mut field_aliases = Vec::with_capacity(alias_len);
        for _ in 0..alias_len {
            if r.u8()? == 1 {
                field_aliases.push(Some(r.string()?));
            } else {
                field_aliases.push(None);
            }
        }
        Ok(ClassChunk {
            name,
            fields,
            embeds,
            native_name,
            field_aliases,
        })
    }
}

impl MethodChunk {
    fn write(&self, w: &mut Writer) {
        w.string(&self.class_name);
        w.string(&self.method_name);
        w.u16(self.function_index);
        w.u8(if self.primitive { 1 } else { 0 });
    }

    fn read(r: &mut Reader) -> CodeResult<MethodChunk> {
        let class_name = r.string()?;
        let method_name = r.string()?;
        let function_index = r.u16()?;
        let primitive = r.u8()? != 0;
        Ok(MethodChunk {
            class_name,
            method_name,
            function_index,
            primitive,
        })
    }
}

impl ModuleChunk {
    fn write_body(&self, w: &mut Writer) {
        self.entry.write(w);
        w.u32(self.functions.len() as u32);
        for f in &self.functions {
            f.write(w);
        }
        w.u32(self.classes.len() as u32);
        for c in &self.classes {
            c.write(w);
        }
        w.u32(self.methods.len() as u32);
        for m in &self.methods {
            m.write(w);
        }
        w.u32(self.interfaces.len() as u32);
        for i in &self.interfaces {
            i.write(w);
        }
        w.u32(self.named_types.len() as u32);
        for t in &self.named_types {
            t.write(w);
        }
        w.u32(self.tags.len() as u32);
        for t in &self.tags {
            t.write(w);
        }
        w.u32(self.native_exports.len() as u32);
        for (name, spec) in &self.native_exports {
            w.string(name);
            w.string(spec);
        }
        w.u32(self.exports.len() as u32);
        for e in &self.exports {
            w.string(e);
        }
        w.u32(self.imports.len() as u32);
        for i in &self.imports {
            w.string(i);
        }
        w.u32(self.top_slots.len() as u32);
        for (name, slot) in &self.top_slots {
            w.string(name);
            w.u16(*slot);
        }
        w.u32(self.mixfix_calls.len() as u32);
        for call in &self.mixfix_calls {
            call.write(w);
        }
    }

    fn read_body(r: &mut Reader) -> CodeResult<ModuleChunk> {
        let entry = Chunk::read(r)?;
        let fn_len = r.u32()? as usize;
        let mut functions = Vec::with_capacity(fn_len);
        for _ in 0..fn_len {
            functions.push(FunctionChunk::read(r)?);
        }
        let class_len = r.u32()? as usize;
        let mut classes = Vec::with_capacity(class_len);
        for _ in 0..class_len {
            classes.push(ClassChunk::read(r)?);
        }
        let method_len = r.u32()? as usize;
        let mut methods = Vec::with_capacity(method_len);
        for _ in 0..method_len {
            methods.push(MethodChunk::read(r)?);
        }
        let iface_len = r.u32()? as usize;
        let mut interfaces = Vec::with_capacity(iface_len);
        for _ in 0..iface_len {
            interfaces.push(InterfaceChunk::read(r)?);
        }
        let named_len = r.u32()? as usize;
        let mut named_types = Vec::with_capacity(named_len);
        for _ in 0..named_len {
            named_types.push(NamedTypeChunk::read(r)?);
        }
        let tag_len = r.u32()? as usize;
        let mut tags = Vec::with_capacity(tag_len);
        for _ in 0..tag_len {
            tags.push(TagChunk::read(r)?);
        }
        let native_export_len = r.u32()? as usize;
        let mut native_exports = Vec::with_capacity(native_export_len);
        for _ in 0..native_export_len {
            native_exports.push((r.string()?, r.string()?));
        }
        let export_len = r.u32()? as usize;
        let mut exports = Vec::with_capacity(export_len);
        for _ in 0..export_len {
            exports.push(r.string()?);
        }
        let import_len = r.u32()? as usize;
        let mut imports = Vec::with_capacity(import_len);
        for _ in 0..import_len {
            imports.push(r.string()?);
        }
        let top_len = r.u32()? as usize;
        let mut top_slots = Vec::with_capacity(top_len);
        for _ in 0..top_len {
            let name = r.string()?;
            let slot = r.u16()?;
            top_slots.push((name, slot));
        }
        let mixfix_len = r.u32()? as usize;
        let mut mixfix_calls = Vec::with_capacity(mixfix_len);
        for _ in 0..mixfix_len {
            mixfix_calls.push(MixfixChunk::read(r)?);
        }
        Ok(ModuleChunk {
            entry,
            functions,
            classes,
            methods,
            interfaces,
            named_types,
            tags,
            native_exports,
            exports,
            imports,
            top_slots,
            mixfix_calls,
        })
    }
}

/// 把模块块编码为完整产物字节（含魔数与版本头）。
pub fn encode_module(module: &ModuleChunk) -> Vec<u8> {
    let mut w = Writer::new();
    w.buf.extend_from_slice(&MAGIC);
    w.u16(BYTECODE_VERSION);
    module.write_body(&mut w);
    w.buf
}

/// 从产物字节解码模块块，校验魔数与版本。
pub fn decode_module(data: &[u8]) -> CodeResult<ModuleChunk> {
    let mut r = Reader::new(data);
    let magic = r.take(MAGIC.len())?;
    if magic != MAGIC {
        return Err("不是凡语言字节码产物（魔数不匹配）".to_string());
    }
    let version = r.u16()?;
    if version != BYTECODE_VERSION {
        return Err(format!(
            "字节码版本 {version} 与当前支持的 {BYTECODE_VERSION} 不匹配，请重新编译"
        ));
    }
    let module = ModuleChunk::read_body(&mut r)?;
    if r.pos != data.len() {
        return Err("字节码产物存在未消费的尾部数据".to_string());
    }
    Ok(module)
}
