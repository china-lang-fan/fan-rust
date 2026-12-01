//! 原生模型编解码探针内建。
//!
//! 供三端（Rust tree/VM、Go）共享 SDK 测试对拍：凡侧声明带 `原生` 契约的模型，
//! 直接把实例传入本内建，宿主侧用 `fan-object` 的 derive trait 解码为 Rust 结构体、
//! 再编码回实例返回，验证「实例直传边界 + 名称契约编解码」整条链路。

use std::rc::Rc;

use fan_object::{
    codec::{IntoFan, TryFromFan},
    NativeSpec, Object,
};

/// 探针结构体：契约键与凡侧 `原生("...")` 字符串严格一致。
#[derive(fan_object::IntoFan, fan_object::TryFromFan, PartialEq, Debug)]
#[fan(type_name = "codec.user")]
struct EchoUser {
    #[fan(rename = "name")]
    name: String,
    // 凡侧字段 `年龄` 无别名，契约键即「年龄」。
    #[fan(rename = "年龄")]
    age: i64,
}

/// 嵌套探针：含一个数组字段，验证集合契约。
#[derive(fan_object::IntoFan, fan_object::TryFromFan, PartialEq, Debug)]
#[fan(type_name = "codec.team")]
struct EchoTeam {
    #[fan(rename = "name")]
    name: String,
    #[fan(rename = "成员")]
    members: Vec<i64>,
}

pub fn specs() -> Vec<NativeSpec> {
    vec![
        NativeSpec::core(
            "codec.echoUser",
            Some(1),
            Rc::new(|_rt, args| {
                let user = EchoUser::try_from_fan(&args[0])?;
                let Object::Instance(inst) = &args[0] else {
                    return Err("codec.echoUser 需要模型实例".to_string());
                };
                Ok(vec![user.into_fan(&inst.class)])
            }),
        ),
        NativeSpec::core(
            "codec.echoList",
            Some(1),
            Rc::new(|_rt, args| {
                let team = EchoTeam::try_from_fan(&args[0])?;
                let Object::Instance(inst) = &args[0] else {
                    return Err("codec.echoList 需要模型实例".to_string());
                };
                Ok(vec![team.into_fan(&inst.class)])
            }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use fan_ast::{DeclType, FieldDecl, Position, Visibility};
    use fan_object::{Class, Instance};

    fn field(name: &str, alias: Option<&str>) -> FieldDecl {
        FieldDecl {
            pos: Position::START,
            name: name.to_string(),
            type_: DeclType::any(),
            visibility: Visibility::File,
            native_alias: alias.map(str::to_string),
        }
    }

    fn 用户蓝图() -> Class {
        let mut c = Class::new("用户");
        c.native_name = Some("codec.user".to_string());
        c.fields = vec![field("姓名", Some("name")), field("年龄", None)];
        c
    }

    #[test]
    fn 探针结构体往返实例() {
        let class = std::rc::Rc::new(用户蓝图());
        let inst = Instance::new(class.clone());
        inst.set("姓名", Object::string("凡"));
        inst.set("年龄", Object::int(3));
        let input = Object::Instance(std::rc::Rc::new(inst));

        let user = EchoUser::try_from_fan(&input).unwrap();
        assert_eq!(
            user,
            EchoUser {
                name: "凡".to_string(),
                age: 3
            }
        );
        let out = user.into_fan(&class);
        let Object::Instance(out_inst) = &out else {
            panic!("应返回实例")
        };
        assert_eq!(out_inst.get("姓名").unwrap().as_str().unwrap(), "凡");
        assert_eq!(out_inst.get("年龄").unwrap().as_int().unwrap(), 3);
    }

    #[test]
    fn 契约名不匹配报错() {
        let mut wrong = 用户蓝图();
        wrong.native_name = Some("other".to_string());
        let inst = Instance::new(std::rc::Rc::new(wrong));
        let err = EchoUser::try_from_fan(&Object::Instance(std::rc::Rc::new(inst)));
        assert!(err.is_err());
    }
}
