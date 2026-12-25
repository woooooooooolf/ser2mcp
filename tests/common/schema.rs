//! 与服务端的派生实现独立，按真实 tools/list 发布的 Draft 2020-12 文档校验。
use std::collections::HashMap;
use std::sync::OnceLock;

use jsonschema::{Validator, draft202012};
use rmcp::model::{CallToolResult, Tool};
use serde_json::Value;

struct Contract {
    input: Validator,
    output: Validator,
}

static TOOLS: OnceLock<HashMap<String, Contract>> = OnceLock::new();

pub fn init(tools: Vec<Tool>) {
    TOOLS.get_or_init(|| {
        tools
            .into_iter()
            .map(|tool| {
                let input = Value::Object((*tool.input_schema).clone());
                let output = Value::Object(
                    (*tool.output_schema.expect("每个工具都必须提供 outputSchema")).clone(),
                );
                let compile = |schema: &Value| {
                    draft202012::meta::validate(schema)
                        .unwrap_or_else(|e| panic!("{} 的 Schema 不符合 2020-12: {e}", tool.name));
                    draft202012::new(schema)
                        .unwrap_or_else(|e| panic!("{} 的 Schema 不能编译: {e}", tool.name))
                };
                let entry = Contract {
                    input: compile(&input),
                    output: compile(&output),
                };
                (tool.name.into_owned(), entry)
            })
            .collect()
    });
}

pub fn verify(name: &str, args: &Value, reply: &CallToolResult) {
    let contract = &TOOLS.get().unwrap()[name];
    let body = reply.structured_content.as_ref().expect("缺少结构化返回");
    if let Err(e) = contract.output.validate(body) {
        // 页可能很大，只打印错误路径。
        panic!(
            "{name} 输出不符合 Schema，数据 {}，规则 {}",
            e.instance_path(),
            e.schema_path()
        );
    }
    assert_eq!(
        reply.is_error,
        body["ok"].as_bool().map(|ok| !ok),
        "{name} 的 ok 与 isError 必须相反"
    );
    if let Err(e) = contract.input.validate(args) {
        assert_eq!(
            body["error"]["code"],
            "invalid_argument",
            "{name} 不应执行违反 Schema 的参数，数据 {}，规则 {}",
            e.instance_path(),
            e.schema_path()
        );
    }
}
