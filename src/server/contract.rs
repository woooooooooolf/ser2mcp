//! MCP 边界。注册时由处理函数的参数和返回类型生成 Schema，调用时沿同一入口解码和封装。
use std::sync::Arc;

use rmcp::{
    handler::server::{
        common::{schema_for_input, schema_for_output},
        router::tool::ToolRoute,
        tool::ToolCallContext,
    },
    model::{CallToolResult, JsonObject, Tool, ToolAnnotations},
};
use schemars::{
    JsonSchema, Schema,
    transform::{RecursiveTransform, Transform},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::Ser2Mcp;
use crate::manager::{ErrorCode, ErrorStage, IoError};

pub(super) const VERSION: &str = "Ser2McpResponseV1";

pub(super) fn invalid(field: &str, message: impl Into<String>) -> IoError {
    IoError::new(ErrorCode::InvalidArgument, ErrorStage::Validate, message).with_field(field)
}

/// 单字段用类型约束。字段之间的依赖由同一条规则生成 JSON Schema 和运行时校验。
pub(super) enum Rule {
    MinProperties(usize),
    Requires(&'static str, &'static str),
    Excludes(&'static str, &'static [&'static str]),
    Payload,
}

impl Rule {
    fn describe(&self, root: &mut Value) {
        match *self {
            Self::MinProperties(n) => root["minProperties"] = json!(n),
            Self::Requires(key, other) => {
                root["dependentRequired"][key] = json!([other]);
                // 默认值只对实际发送生效，自动填表不能使纯等待请求变成非法请求。
                if let Some(default) = root["properties"][key]
                    .as_object_mut()
                    .and_then(|p| p.remove("default"))
                {
                    root["dependentSchemas"][other]["properties"][key]["default"] = default;
                }
            }
            Self::Excludes(key, others) => {
                let cases: Vec<_> = others.iter().map(|k| json!({"required":[k]})).collect();
                root["dependentSchemas"][key] = json!({"not":{"anyOf":cases}});
                // 只在没有游标的实时读取分支提供等待参数默认值。
                let mut defaults = json!({});
                for &name in others {
                    if let Some(default) = root["properties"][name]
                        .as_object_mut()
                        .and_then(|p| p.remove("default"))
                    {
                        defaults[name]["default"] = default;
                    }
                }
                root["if"] = json!({"not":{"required":[key]}});
                root["then"] = json!({"properties":defaults});
            }
            Self::Payload => {
                let payload = &mut root["dependentSchemas"]["data"];
                payload["if"] = json!({"properties":{"data":{"const":""}}});
                payload["then"] =
                    json!({"required":["newline"],"properties":{"newline":{"enum":["lf","crlf"]}}});
            }
        }
    }

    fn check(&self, args: &JsonObject) -> Result<(), IoError> {
        match *self {
            Self::MinProperties(n) if args.len() < n => Err(IoError::new(
                ErrorCode::InvalidArgument,
                ErrorStage::Validate,
                "请指定至少一项要修改的串口配置",
            )),
            Self::Requires(key, other) if args.contains_key(key) && !args.contains_key(other) => {
                let field = if other == "data" { key } else { other };
                Err(invalid(field, format!("提供 {key} 时还需要 {other}")))
            }
            Self::Excludes(key, others) if args.contains_key(key) => {
                if let Some(&other) = others.iter().find(|&&s| args.contains_key(s)) {
                    return Err(invalid(
                        other,
                        format!("指定 {key} 读取快照时不能同时设置 {other}"),
                    ));
                }
                Ok(())
            }
            Self::Payload
                if args.get("data").and_then(Value::as_str) == Some("")
                    && !matches!(
                        args.get("newline").and_then(Value::as_str),
                        Some("lf" | "crlf")
                    ) =>
            {
                Err(invalid("data", "空 data 必须显式附加 lf 或 crlf"))
            }
            _ => Ok(()),
        }
    }
}

pub(super) trait Arguments: DeserializeOwned + JsonSchema + Send + 'static {
    const RULES: &'static [Rule] = &[];
}

// 仅对发送侧默认的 hex 分支声明分组语法，文本载荷无需转义成 hex。
// 解码后的模式字节数和设备缓冲容量取决于实际内容和会话，由执行层复核。
const HEX_GROUPS: &str = r"^[ \t\r\n,;]*(?:0[xX])?(?:[0-9a-fA-F]{2})+(?:[ \t\r\n,;]+(?:0[xX])?(?:[0-9a-fA-F]{2})+)*[ \t\r\n,;]*$";
const NON_BLANK: [&str; 3] = ["port", "path", "snapshot_id"];

// 工具定义自包含。把仅由有文档的字符串常量形成的 oneOf 还原为枚举，
// 省去每个工具重复的输出注释和非标准整数 format，不删除约束和实际的同名业务字段。
fn wire_schema(raw: JsonObject, output: bool) -> JsonObject {
    let mut schema = Schema::from(raw);
    RecursiveTransform(|s: &mut Schema| {
        let Some(obj) = s.as_object_mut() else { return };
        if output {
            obj.remove("description");
        }
        if obj
            .get("format")
            .and_then(Value::as_str)
            .is_some_and(|f| f.starts_with("uint"))
        {
            obj.remove("format");
        }
        if let Some(items) = obj.get("oneOf").and_then(Value::as_array)
            && !items.is_empty()
            && items.iter().all(|v| {
                v["type"] == "string"
                    && v["const"].is_string()
                    && v.as_object()
                        .unwrap()
                        .keys()
                        .all(|k| matches!(k.as_str(), "type" | "const" | "description"))
            })
        {
            let choices = items.iter().map(|v| v["const"].clone()).collect();
            obj.remove("oneOf");
            obj.insert("type".into(), json!("string"));
            obj.insert("enum".into(), Value::Array(choices));
        }
    })
    .transform(&mut schema);
    let Value::Object(root) = schema.to_value() else {
        unreachable!()
    };
    root
}

fn input_schema<I: Arguments>() -> Arc<JsonObject> {
    let raw = schema_for_input::<I>().expect("工具参数必须是对象");
    let mut root = Value::Object((*raw).clone());
    if root.get("properties").is_none() {
        root["properties"] = json!({});
    }
    for field in NON_BLANK {
        if let Some(property) = root["properties"].get_mut(field) {
            property["pattern"] = json!(r"\S");
            property["not"] = json!({"pattern":r"\u0000"});
        }
    }
    for rule in I::RULES {
        rule.describe(&mut root);
    }
    let mut conditional = Vec::new();
    for (data, mode) in [
        ("data", "mode"),
        ("reply", "reply_mode"),
        ("pattern", "pattern_mode"),
    ] {
        if root["properties"].get(data).is_none() {
            continue;
        }
        let hex = if data == "data" {
            json!({"anyOf":[{"const":""},{"pattern":HEX_GROUPS}]})
        } else {
            json!({"pattern":HEX_GROUPS})
        };
        let mut branch = json!({
            "if":{"properties":{(mode):{"const":"hex"}}},
            "then":{"properties":{(data):hex}},
        });
        if data == "pattern" {
            // UTF-8 字符数提供静态必要条件，字节上限在解码后精确复核。
            branch["else"] =
                json!({"properties":{"pattern":{"maxLength":crate::manager::MAX_PATTERN_SIZE}}});
        }
        conditional.push(branch);
    }
    if !conditional.is_empty() {
        root["allOf"] = Value::Array(conditional);
    }
    let Value::Object(map) = root else {
        unreachable!()
    };
    Arc::new(wire_schema(map, false))
}

fn decode<I: Arguments>(args: JsonObject, schema: &JsonObject) -> Result<I, IoError> {
    // 缺字段、拼写错误直接从真实字段表定位，不解析 serde 的英文错误文字。
    let props = &schema["properties"];
    for (key, value) in &args {
        if props.get(key).is_none() {
            return Err(invalid(key, "未知参数，请检查 tools/list 中的字段名"));
        }
        if value.is_object() || value.is_array() {
            return Err(invalid(key, "此字段只能使用声明的字符串、整数或布尔值"));
        }
        if value.is_null() {
            return Err(invalid(key, "参数不能为 null，未使用的可选参数请省略"));
        }
        if NON_BLANK.contains(&key.as_str())
            && value
                .as_str()
                .is_some_and(|s| s.trim().is_empty() || s.contains('\0'))
        {
            return Err(invalid(key, "不得为空白或含 NUL 字符"));
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !args.contains_key(key) {
                return Err(invalid(key, format!("缺少必填参数 {key}")));
            }
        }
    }
    for rule in I::RULES {
        rule.check(&args)?;
    }
    serde_path_to_error::deserialize(Value::Object(args)).map_err(|e| {
        let message = format!("参数值无效，{}", e.inner());
        match e.path().iter().next() {
            Some(serde_path_to_error::Segment::Map { key }) => invalid(key, message),
            _ => IoError::new(ErrorCode::InvalidArgument, ErrorStage::Validate, message),
        }
    })
}

#[derive(Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "T")]
    result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "IoError")]
    error: Option<IoError>,
}

fn output_schema<T: JsonSchema + 'static>() -> Arc<JsonObject> {
    let mut root = (*schema_for_output::<Envelope<T>>()).clone();
    root.insert("title".into(), json!(VERSION));
    // 两个分支互斥，即使额外字段被禁止，也不能让 result 和 error 同时出现。
    root.insert("oneOf".into(),json!([
        {"properties":{"ok":{"const":true}},"required":["ok","result"],"not":{"required":["error"]}},
        {"properties":{"ok":{"const":false}},"required":["ok","error"],"not":{"required":["result"]}}
    ]));
    Arc::new(wire_schema(root, true))
}

// 错误信息可能源于任意长的路径、端口名或无效字段，不准绕过接收侧的响应预算。
fn shorten(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push('…');
    }
}

pub(super) fn render<T: Serialize>(outcome: Result<T, IoError>) -> CallToolResult {
    let body = match outcome {
        Ok(result) => Envelope {
            ok: true,
            result: Some(result),
            error: None,
        },
        Err(mut error) => {
            shorten(&mut error.message, 1024);
            if let Some(detail) = &mut error.device_error {
                shorten(detail, 1024);
            }
            if let Some(name) = &mut error.field {
                shorten(name, 128);
            }
            Envelope {
                ok: false,
                result: None,
                error: Some(error),
            }
        }
    };
    if body.ok {
        CallToolResult::structured(json!(body))
    } else {
        CallToolResult::structured_error(json!(body))
    }
}

#[derive(Clone, Copy)]
pub(super) enum Access {
    /// 只查询服务端状态。
    Status,
    /// 枚举设备或检查本地文件，不改变串口状态。
    Inspect,
    /// 可能消费数据、改变设备或会话。重复操作可能产生额外副作用。
    Mutate,
}

impl Access {
    fn annotations(self) -> ToolAnnotations {
        let read_only = !matches!(self, Self::Mutate);
        ToolAnnotations::new()
            .read_only(read_only)
            .destructive(!read_only)
            .idempotent(read_only)
            .open_world(!matches!(self, Self::Status))
    }
}

/// 类型参数从实际处理函数推断。运行时校验、工具发现与输出序列化共用相同类型。
pub(super) fn route<I, O, F>(
    name: &'static str,
    description: &'static str,
    access: Access,
    action: fn(Ser2Mcp, I, CancellationToken) -> F,
) -> ToolRoute<Ser2Mcp>
where
    I: Arguments,
    O: JsonSchema + Serialize + Send + 'static,
    F: Future<Output = Result<O, IoError>> + Send + 'static,
{
    let schema = input_schema::<I>();
    let attr = Tool::new(name, description, schema.clone())
        .with_raw_output_schema(output_schema::<O>())
        .with_annotations(access.annotations());
    ToolRoute::new_dyn(attr, move |ctx: ToolCallContext<'_, Ser2Mcp>| {
        let service = ctx.service.clone();
        let token = ctx.request_context.ct;
        let args = decode::<I>(ctx.arguments.unwrap_or_default(), &schema);
        Box::pin(async move {
            let response = match args {
                Ok(args) if !token.is_cancelled() => action(service, args, token).await,
                Ok(_) => Err(IoError::new(
                    ErrorCode::Cancelled,
                    ErrorStage::Dispatch,
                    "请求已取消",
                )),
                Err(e) => Err(e),
            };
            Ok(render(response).into())
        })
    })
}
