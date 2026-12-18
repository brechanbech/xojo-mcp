use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use crate::ide::communicator::Communicator;
use crate::mcp::protocol::*;
use crate::mcp::resources;
use crate::mcp::tool::*;

pub struct Server {
    tools: Vec<Box<dyn Tool>>,
    ide: Option<Communicator>,
    docs_path: Option<PathBuf>,
    exe_dir: PathBuf,
    verbose: bool,
    read_only: bool,
}

impl Server {
    pub fn new(
        tools: Vec<Box<dyn Tool>>,
        ide: Option<Communicator>,
        docs_path: Option<PathBuf>,
        exe_dir: PathBuf,
        verbose: bool,
        read_only: bool,
    ) -> Self {
        Self {
            tools,
            ide,
            docs_path,
            exe_dir,
            verbose,
            read_only,
        }
    }

    /// Whether a tool is hidden/blocked in the current mode. A mutating tool
    /// is unavailable when the server is running read-only.
    fn is_blocked(&self, tool: &dyn Tool) -> bool {
        self.read_only && tool.mutates()
    }

    /// Run the stdin/stdout JSON-RPC loop. Does not return.
    pub fn run(&self) -> ! {
        if self.verbose {
            eprintln!("{SERVER_NAME} starting...");
        }

        let stdin = io::stdin();
        let reader = stdin.lock();
        let stdout = io::stdout();
        let mut writer = stdout.lock();

        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break, // EOF or IO error
            };
            if line.is_empty() {
                continue;
            }

            if self.verbose {
                eprintln!("{SERVER_NAME} received: {line}");
            }

            let request: JsonRpcRequest = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    let resp = JsonRpcResponse::error(
                        Value::Null,
                        ErrorCode::ParseError,
                        format!("JSON parsing error: {e}"),
                    );
                    Self::write_response(&mut writer, &resp);
                    continue;
                }
            };

            let id = request.id.clone().unwrap_or(Value::Null);

            // Notifications don't have an id.
            if request.id.is_none() {
                let is_notification = request
                    .method
                    .as_deref()
                    .is_some_and(|m| m.starts_with("notifications/"));
                if !is_notification {
                    let resp = JsonRpcResponse::error(
                        Value::Null,
                        ErrorCode::InvalidRequest,
                        "Missing `id` in request.",
                    );
                    Self::write_response(&mut writer, &resp);
                    continue;
                }
            }

            if let Some(resp) = self.process_request(&request, &id) {
                Self::write_response(&mut writer, &resp);
            }
        }

        std::process::exit(0);
    }

    fn write_response(writer: &mut impl Write, resp: &JsonRpcResponse) {
        let json = serde_json::to_string(resp).expect("failed to serialize response");
        let _ = writeln!(writer, "{json}");
        let _ = writer.flush();
    }

    fn process_request(&self, request: &JsonRpcRequest, id: &Value) -> Option<JsonRpcResponse> {
        let method = match &request.method {
            Some(m) => m.as_str(),
            None => {
                return Some(JsonRpcResponse::error(
                    id.clone(),
                    ErrorCode::InvalidRequest,
                    "Missing `method` key in JSON request.",
                ));
            }
        };

        if self.verbose {
            eprintln!("Processing method: {method}");
        }

        match method {
            "initialize" => Some(self.handle_initialize(id, request)),
            "tools/list" => Some(self.handle_tools_list(id)),
            "tools/call" => Some(self.handle_tools_call(id, request)),
            "resources/list" => Some(self.handle_resources_list(id)),
            "resources/read" => Some(self.handle_resources_read(id, request)),
            "ping" => Some(JsonRpcResponse::success(id.clone(), json!({}))),
            m if m.starts_with("notifications/") => {
                self.handle_notification(m, request.params.as_ref());
                None
            }
            _ => Some(JsonRpcResponse::error(
                id.clone(),
                ErrorCode::MethodNotFound,
                format!("Method not found: {method}"),
            )),
        }
    }

    fn handle_initialize(&self, id: &Value, request: &JsonRpcRequest) -> JsonRpcResponse {
        let requested = request
            .params
            .as_ref()
            .and_then(|p| p.get("protocolVersion"))
            .and_then(|v| v.as_str());

        let negotiated = negotiate_protocol_version(requested);

        if self.verbose && requested != Some(negotiated) {
            match requested {
                Some(r) => eprintln!(
                    "Client requested protocol {r}, which xmcp does not support; \
                     offering {negotiated}."
                ),
                None => eprintln!("Client requested no protocol version; offering {negotiated}."),
            }
        }

        let result = json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {},
                "resources": {}
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION
            }
        });
        JsonRpcResponse::success(id.clone(), result)
    }

    fn handle_tools_list(&self, id: &Value) -> JsonRpcResponse {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .filter(|t| !self.is_blocked(t.as_ref()))
            .map(|t| tool_to_json(t.as_ref(), self.read_only))
            .collect();
        JsonRpcResponse::success(id.clone(), json!({ "tools": tools }))
    }

    fn handle_tools_call(&self, id: &Value, request: &JsonRpcRequest) -> JsonRpcResponse {
        let params = match &request.params {
            Some(p) => p,
            None => {
                return JsonRpcResponse::error(
                    id.clone(),
                    ErrorCode::InvalidRequest,
                    "Missing `params` key in request.",
                );
            }
        };

        let tool_name = match params.get("name").and_then(|v| v.as_str()) {
            Some(n) => n,
            None => {
                return JsonRpcResponse::error(
                    id.clone(),
                    ErrorCode::InvalidRequest,
                    "Missing tool `name` in params.",
                );
            }
        };

        let tool = match self.tools.iter().find(|t| t.name() == tool_name) {
            Some(t) => t,
            None => {
                return JsonRpcResponse::error(
                    id.clone(),
                    ErrorCode::MethodNotFound,
                    format!("There is no tool named `{tool_name}`."),
                );
            }
        };

        if self.is_blocked(tool.as_ref()) {
            return JsonRpcResponse::error(
                id.clone(),
                ErrorCode::InvalidRequest,
                format!(
                    "The `{tool_name}` tool modifies the project and is disabled because \
                     xmcp is running in read-only mode."
                ),
            );
        }

        let arguments = match params.get("arguments") {
            Some(Value::Object(map)) => map
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<std::collections::HashMap<String, Value>>(),
            Some(_) => {
                return JsonRpcResponse::error(
                    id.clone(),
                    ErrorCode::InvalidParams,
                    "The `arguments` value is not a valid object.",
                );
            }
            None => std::collections::HashMap::new(),
        };

        // A get/set tool stays available read-only, but only for the get:
        // passing one of its write arguments, even as null, is a set.
        if self.read_only
            && let Some(arg) = tool
                .write_args()
                .iter()
                .find(|a| arguments.contains_key(**a))
        {
            return JsonRpcResponse::error(
                id.clone(),
                ErrorCode::InvalidRequest,
                format!(
                    "Passing `{arg}` makes `{tool_name}` modify the project, which is disabled \
                     because xmcp is running in read-only mode. Call it without `{arg}` to read \
                     the current value."
                ),
            );
        }

        if let Err(msg) = validate_arguments(tool.as_ref(), &arguments) {
            if self.verbose {
                eprintln!("{msg}");
            }
            return JsonRpcResponse::error(id.clone(), ErrorCode::InvalidParams, msg);
        }

        if self.verbose {
            eprintln!("Calling tool: {tool_name}");
        }

        let ctx = ToolContext {
            ide: self.ide.as_ref(),
            docs_path: self.docs_path.as_deref(),
            exe_dir: &self.exe_dir,
            verbose: self.verbose,
        };

        let result = tool.run(&arguments, &ctx);
        self.tool_response(id, &result)
    }

    fn tool_response(&self, id: &Value, result: &ToolResult) -> JsonRpcResponse {
        let mut res = json!({
            "content": [{
                "type": "text",
                "text": result.output
            }]
        });
        if result.is_error {
            res.as_object_mut()
                .unwrap()
                .insert("isError".into(), Value::Bool(true));
        }
        JsonRpcResponse::success(id.clone(), res)
    }

    fn handle_resources_list(&self, id: &Value) -> JsonRpcResponse {
        let result = resources::resources_list(&self.exe_dir);
        JsonRpcResponse::success(id.clone(), result)
    }

    fn handle_resources_read(&self, id: &Value, request: &JsonRpcRequest) -> JsonRpcResponse {
        let uri = request
            .params
            .as_ref()
            .and_then(|p| p.get("uri"))
            .and_then(|v| v.as_str())
            .unwrap_or("");

        match resources::resources_read(uri, &self.exe_dir) {
            Ok(result) => JsonRpcResponse::success(id.clone(), result),
            Err(msg) => JsonRpcResponse::error(id.clone(), ErrorCode::InvalidParams, msg),
        }
    }

    #[cfg(test)]
    fn tools_list_names(&self) -> Vec<String> {
        let resp = self.handle_tools_list(&Value::Null);
        resp.result
            .and_then(|r| r.get("tools").cloned())
            .and_then(|t| t.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(String::from))
            .collect()
    }

    fn handle_notification(&self, method: &str, params: Option<&Value>) {
        if !self.verbose {
            return;
        }
        let kind = method.strip_prefix("notifications/").unwrap_or(method);
        match kind {
            "initialized" => eprintln!("MCP Client successfully initialised."),
            "cancelled" => {
                let req_id = params
                    .and_then(|p| p.get("requestId"))
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".into());
                eprintln!("The MCP client wants to cancel request {req_id}.");
            }
            "progress" => eprintln!("The MCP server has reported progress."),
            "roots/list_changed" => eprintln!("`roots/list_changed` notification received."),
            _ => eprintln!("Unknown MCP client notification received."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::protocol::{ErrorCode, JsonRpcRequest};

    /// The tools read-only mode must hide and reject.
    const MUTATING: &[&str] = &[
        "set_code",
        "edit_code",
        "set_declaration",
        "set_selected_text",
        "create_project_item",
        "revert_project",
        "save_project",
        "agentic_reload",
        "run_ide_script",
    ];

    /// The get/set tools read-only mode limits to reading.
    const READS_ONLY: &[&str] = &["property_value", "constant_value", "get_item_description"];

    fn server(read_only: bool) -> Server {
        Server::new(
            crate::tools::all_tools(),
            None,
            None,
            PathBuf::from("."),
            false,
            read_only,
        )
    }

    #[test]
    fn read_write_mode_lists_all_tools() {
        let names = server(false).tools_list_names();
        assert_eq!(names.len(), crate::tools::all_tools().len());
        for m in MUTATING {
            assert!(names.contains(&m.to_string()), "{m} should be listed");
        }
    }

    #[test]
    fn read_only_mode_hides_exactly_the_mutating_tools() {
        let names = server(true).tools_list_names();
        assert_eq!(
            names.len(),
            crate::tools::all_tools().len() - MUTATING.len()
        );
        for m in MUTATING {
            assert!(!names.contains(&m.to_string()), "{m} must be hidden");
        }
        // A read tool is still present.
        assert!(names.contains(&"get_code".to_string()));
    }

    #[test]
    fn read_only_mode_rejects_a_mutating_call() {
        let req = JsonRpcRequest {
            id: Some(json!(1)),
            method: Some("tools/call".into()),
            params: Some(json!({ "name": "set_code", "arguments": {} })),
        };
        let resp = server(true).handle_tools_call(&json!(1), &req);
        let err = resp.error.expect("call should be rejected");
        assert_eq!(err.code, ErrorCode::InvalidRequest as i32);
        assert!(err.message.contains("read-only"));
    }

    #[test]
    fn read_only_mode_allows_a_read_call_through() {
        // No IDE is connected, so the call fails at the IDE layer — but it must
        // get past the read-only gate rather than being rejected as blocked.
        let req = JsonRpcRequest {
            id: Some(json!(1)),
            method: Some("tools/call".into()),
            params: Some(json!({ "name": "get_code", "arguments": {} })),
        };
        let resp = server(true).handle_tools_call(&json!(1), &req);
        // Success envelope with an isError tool result (IDE not connected),
        // not a JSON-RPC error about read-only mode.
        assert!(resp.error.is_none());
    }

    fn listed(server: &Server, name: &str) -> Value {
        let resp = server.handle_tools_list(&Value::Null);
        resp.result.unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} not listed"))
            .clone()
    }

    fn call(server: &Server, name: &str, arguments: Value) -> JsonRpcResponse {
        let req = JsonRpcRequest {
            id: Some(json!(1)),
            method: Some("tools/call".into()),
            params: Some(json!({ "name": name, "arguments": arguments })),
        };
        server.handle_tools_call(&json!(1), &req)
    }

    #[test]
    fn read_only_mode_lists_get_set_tools_as_reads() {
        let ro = server(true);
        let rw = server(false);
        for name in READS_ONLY {
            let tool = listed(&ro, name);
            assert!(
                tool["inputSchema"]["properties"].get("value").is_none(),
                "{name} must not offer `value` read-only"
            );
            assert_eq!(tool["annotations"]["readOnlyHint"], true, "{name}");

            let tool = listed(&rw, name);
            assert!(
                tool["inputSchema"]["properties"].get("value").is_some(),
                "{name} must offer `value` read-write"
            );
            assert_eq!(tool["annotations"]["readOnlyHint"], false, "{name}");
        }
    }

    #[test]
    fn read_only_mode_keeps_agentic_run_without_its_reload() {
        // What is left still runs the app, so it must not be hinted read-only.
        let ro = server(true);
        let tool = listed(&ro, "agentic_run");
        assert!(tool["inputSchema"]["properties"].get("reload").is_none());
        assert!(
            tool["inputSchema"]["properties"]
                .get("project_dir")
                .is_some()
        );
        assert_eq!(tool["annotations"]["readOnlyHint"], false);

        let req = JsonRpcRequest {
            id: Some(json!(1)),
            method: Some("tools/call".into()),
            params: Some(json!({
                "name": "agentic_run",
                "arguments": { "project_dir": "/nowhere", "reload": "App" }
            })),
        };
        let resp = ro.handle_tools_call(&json!(1), &req);
        assert!(resp.error.is_some(), "a reload must be refused read-only");
    }

    #[test]
    fn read_only_mode_refuses_a_set_through_a_get_set_tool() {
        // Null too: the tools treat the key's presence as a set.
        for value in [json!("x"), Value::Null] {
            for name in READS_ONLY {
                let args = json!({ "name": "App.kX", "location": "App", "value": value });
                let err = call(&server(true), name, args)
                    .error
                    .unwrap_or_else(|| panic!("{name} set with {value} should be refused"));
                assert_eq!(err.code, ErrorCode::InvalidRequest as i32);
                assert!(err.message.contains("read-only"), "{}", err.message);
            }
        }
    }

    #[test]
    fn read_only_mode_lets_a_get_through_a_get_set_tool() {
        // No IDE: the get fails at the IDE layer, past the read-only gate.
        for name in READS_ONLY {
            let args = if *name == "get_item_description" {
                json!({ "location": "App" })
            } else {
                json!({ "name": "App.kX" })
            };
            let resp = call(&server(true), name, args);
            assert!(resp.error.is_none(), "{name}: {:?}", resp.error);
        }
    }
}
