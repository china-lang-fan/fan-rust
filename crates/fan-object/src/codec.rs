//! 宿主值与凡 `Object` 的编解码契约。
//!
//! 凡模型实例（`Object::Instance`）可直接穿越原生边界：宿主结构体实现
//! [`IntoFan`] / [`TryFromFan`] 即可在原生闭包内与实例互转。trait 只依赖
//! [`Class`] 类结构，不依赖 `Runtime`，也不引入任何注册表——实例自带蓝图，
//! 编码方向由调用方显式传入目标模型的 `Class`。
//!
//! 名称契约：字段的宿主契约键取 `FieldDecl.native_alias`，无别名时即凡字段名。
//! 宿主侧（derive / 手写 impl）用同一字符串定位字段。

use std::collections::HashMap;

use fan_ast::FieldDecl;

use crate::{Class, Instance, Object};

// ----------------------------------------------------------------- 契约键辅助

/// 按契约键在类字段声明中定位字段：`native_alias` 命中或字段名本身命中。
pub fn resolve_field<'a>(class: &'a Class, contract_key: &str) -> Option<&'a FieldDecl> {
    class
        .fields
        .iter()
        .find(|f| f.native_alias.as_deref() == Some(contract_key) || f.name == contract_key)
}

/// 反向：给定凡字段名，取其契约键（有别名用别名，否则用字段名）。
pub fn contract_key_of(field: &FieldDecl) -> &str {
    field.native_alias.as_deref().unwrap_or(&field.name)
}

/// 从实例按契约键读取值；字段不存在或实例未存该字段返回 `None`。
pub fn read_by_contract(instance: &Instance, contract_key: &str) -> Option<Object> {
    let field = resolve_field(&instance.class, contract_key)?;
    instance.get(&field.name)
}

/// 类型不匹配的统一错误文案。
pub fn type_mismatch(context: &str, expected: &str, actual: &Object) -> String {
    format!("{context} 期望 {expected}，实际是 {}", actual.kind())
}

// ----------------------------------------------------------------- trait

/// Rust 宿主值 → 凡 `Object`。
///
/// 结构体实现通常产出 `Object::Instance`，`class` 为目标模型蓝图；
/// 基础类型实现忽略 `class`，直接产出对应标量/集合 Object。
pub trait IntoFan {
    fn into_fan(self, class: &Class) -> Object;
}

/// 凡 `Object` → Rust 宿主值。类型不符或结构缺失时返回中文错误。
///
/// 解码所需蓝图从 `Object::Instance` 自带的 `class` 自取，故签名不带 Runtime。
pub trait TryFromFan: Sized {
    fn try_from_fan(obj: &Object) -> Result<Self, String>;
}

// ------------------------------------------------- 基础类型 impl（不依赖 Class）

impl IntoFan for Object {
    fn into_fan(self, _class: &Class) -> Object {
        self
    }
}

impl TryFromFan for Object {
    fn try_from_fan(obj: &Object) -> Result<Self, String> {
        Ok(obj.clone())
    }
}

impl IntoFan for i64 {
    fn into_fan(self, _class: &Class) -> Object {
        Object::int(self)
    }
}
impl TryFromFan for i64 {
    fn try_from_fan(obj: &Object) -> Result<Self, String> {
        obj.as_int()
            .ok_or_else(|| type_mismatch("整数字段", "整数", obj))
    }
}

impl IntoFan for f64 {
    fn into_fan(self, _class: &Class) -> Object {
        Object::float(self)
    }
}
impl TryFromFan for f64 {
    fn try_from_fan(obj: &Object) -> Result<Self, String> {
        obj.as_float()
            .ok_or_else(|| type_mismatch("小数字段", "小数", obj))
    }
}

impl IntoFan for bool {
    fn into_fan(self, _class: &Class) -> Object {
        Object::bool_of(self)
    }
}
impl TryFromFan for bool {
    fn try_from_fan(obj: &Object) -> Result<Self, String> {
        match obj {
            Object::Bool(b) => Ok(*b),
            other => Err(type_mismatch("布尔字段", "布尔", other)),
        }
    }
}

impl IntoFan for String {
    fn into_fan(self, _class: &Class) -> Object {
        Object::string(self)
    }
}
impl TryFromFan for String {
    fn try_from_fan(obj: &Object) -> Result<Self, String> {
        obj.as_str()
            .ok_or_else(|| type_mismatch("字符串字段", "字符串", obj))
    }
}

impl IntoFan for &str {
    fn into_fan(self, _class: &Class) -> Object {
        Object::string(self)
    }
}

/// 单元类型编码为空值。
impl IntoFan for () {
    fn into_fan(self, _class: &Class) -> Object {
        Object::nil()
    }
}

/// `None` 编码为空；`Some(v)` 取内部值的编码。
impl<T: IntoFan> IntoFan for Option<T> {
    fn into_fan(self, class: &Class) -> Object {
        match self {
            Some(v) => v.into_fan(class),
            None => Object::nil(),
        }
    }
}

impl<T: TryFromFan> TryFromFan for Option<T> {
    fn try_from_fan(obj: &Object) -> Result<Self, String> {
        match obj {
            Object::Nil => Ok(None),
            other => T::try_from_fan(other).map(Some),
        }
    }
}

/// 向量编码为数组 Object，元素递归转换。
impl<T: IntoFan> IntoFan for Vec<T> {
    fn into_fan(self, class: &Class) -> Object {
        Object::array(self.into_iter().map(|v| v.into_fan(class)).collect())
    }
}

impl<T: TryFromFan> TryFromFan for Vec<T> {
    fn try_from_fan(obj: &Object) -> Result<Self, String> {
        match obj {
            Object::Array(arr) => arr
                .elements()
                .iter()
                .map(T::try_from_fan)
                .collect::<Result<Vec<_>, _>>(),
            other => Err(type_mismatch("数组字段", "数组", other)),
        }
    }
}

/// 字符串键映射编码为字典 Object。
impl<T: IntoFan> IntoFan for HashMap<String, T> {
    fn into_fan(self, class: &Class) -> Object {
        let mut dict = crate::FanDict::new();
        for (k, v) in self {
            dict.set(Object::string(k), v.into_fan(class));
        }
        Object::Dict(dict)
    }
}

// ----------------------------------------------------------------- 实例构造辅助

/// 按传入蓝图构造一个零值实例，供结构体 `IntoFan` 实现回填字段。
pub fn new_instance(class: &Class) -> Instance {
    Instance::new(std::rc::Rc::new(class.clone()))
}

/// 校验实例的模型原生契约名与目标类型一致；无原生声明的模型跳过校验
/// （仅按类名兜底判断由调用方在需要时自行加强）。
pub fn check_native_name(instance: &Instance, expected: &str, context: &str) -> Result<(), String> {
    match &instance.class.native_name {
        Some(name) if name == expected => Ok(()),
        Some(name) => Err(format!(
            "{context} 模型契约名不匹配：期望 {expected}，实际 {name}"
        )),
        None => Err(format!(
            "{context} 模型 {} 未声明原生类型绑定",
            instance.class.name
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fan_ast::{DeclType, Visibility};

    fn field(name: &str, alias: Option<&str>) -> FieldDecl {
        FieldDecl {
            pos: fan_ast::Position::START,
            name: name.to_string(),
            type_: DeclType::any(),
            visibility: Visibility::File,
            native_alias: alias.map(str::to_string),
        }
    }

    fn class() -> Class {
        let mut c = Class::new("用户");
        c.native_name = Some("user".to_string());
        c.fields = vec![field("姓名", Some("name")), field("年龄", None)];
        c
    }

    #[test]
    fn 契约键解析别名与同名() {
        let c = class();
        assert_eq!(resolve_field(&c, "name").unwrap().name, "姓名");
        assert_eq!(resolve_field(&c, "年龄").unwrap().name, "年龄");
        assert!(resolve_field(&c, "不存在").is_none());
        assert_eq!(contract_key_of(&c.fields[0]), "name");
        assert_eq!(contract_key_of(&c.fields[1]), "年龄");
    }

    #[test]
    fn 基础类型往返() {
        let c = class();
        assert_eq!(i64::try_from_fan(&42i64.into_fan(&c)).unwrap(), 42);
        assert_eq!(
            String::try_from_fan(&"甲".to_string().into_fan(&c)).unwrap(),
            "甲"
        );
        assert!(bool::try_from_fan(&Object::int(1)).is_err());
    }

    #[test]
    fn 可选与集合转换() {
        let c = class();
        let none: Option<i64> = None;
        assert!(matches!(none.into_fan(&c), Object::Nil));
        assert_eq!(Option::<i64>::try_from_fan(&Object::Nil).unwrap(), None);
        let v = vec![1i64, 2, 3];
        let obj = v.clone().into_fan(&c);
        assert_eq!(Vec::<i64>::try_from_fan(&obj).unwrap(), v);
    }

    #[test]
    fn 实例按契约键读写与名校验() {
        let c = std::rc::Rc::new(class());
        let inst = Instance::new(c.clone());
        inst.set("姓名", Object::string("凡"));
        inst.set("年龄", Object::int(3));
        assert_eq!(
            read_by_contract(&inst, "name").unwrap().as_str().unwrap(),
            "凡"
        );
        assert!(check_native_name(&inst, "user", "解码").is_ok());
        assert!(check_native_name(&inst, "other", "解码").is_err());
    }

    // ------------------------------------------------ derive 端到端

    #[derive(crate::IntoFan, crate::TryFromFan, PartialEq, Debug)]
    #[fan(type_name = "user")]
    struct UserProbe {
        #[fan(rename = "name")]
        name: String,
        age: i64,
        #[fan(skip)]
        ignored: bool,
    }

    fn 用户蓝图() -> Class {
        let mut c = Class::new("用户");
        c.native_name = Some("user".to_string());
        c.fields = vec![field("姓名", Some("name")), field("年龄", Some("age"))];
        c
    }

    #[test]
    fn derive结构体与实例双向往返() {
        let class = 用户蓝图();
        let user = UserProbe {
            name: "凡".to_string(),
            age: 3,
            ignored: true,
        };
        let obj = user.into_fan(&class);
        let Object::Instance(inst) = &obj else {
            panic!("应编码为实例，实际 {}", obj.kind())
        };
        assert_eq!(inst.class.native_name.as_deref(), Some("user"));
        // skip 字段不写入；rename 字段走契约键。
        assert_eq!(
            read_by_contract(inst, "name").unwrap().as_str().unwrap(),
            "凡"
        );
        assert_eq!(read_by_contract(inst, "age").unwrap().as_int().unwrap(), 3);

        let back = UserProbe::try_from_fan(&obj).unwrap();
        assert_eq!(back.name, "凡");
        assert_eq!(back.age, 3);
        assert!(!back.ignored); // skip 字段取 Default
    }

    #[test]
    fn derive解码拒绝错误模型与非实例() {
        let class = 用户蓝图();
        // 非实例
        assert!(UserProbe::try_from_fan(&Object::int(1)).is_err());
        // 契约名不匹配：换一个蓝图
        let mut other = Class::new("别的");
        other.native_name = Some("other".to_string());
        other.fields = class.fields.clone();
        let wrong = UserProbe {
            name: "乙".to_string(),
            age: 2,
            ignored: false,
        }
        .into_fan(&other);
        assert!(UserProbe::try_from_fan(&wrong).is_err());
    }
}
