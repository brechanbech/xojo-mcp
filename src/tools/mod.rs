pub mod agentic_tools;
pub mod cost_tool;
pub mod debug_tools;
pub mod doc_tools;
pub mod format_tools;
pub mod ide_tools;

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;

use crate::mcp::tool::{Tool, ToolContext, ToolResult};

/// Return all 32 tools.
pub fn all_tools() -> Vec<Box<dyn Tool>> {
    vec![
        Box::new(ide_tools::ListProjectItems),
        Box::new(ide_tools::GetCurrentLocation),
        Box::new(ide_tools::SelectProjectItem),
        Box::new(ide_tools::GetCode),
        Box::new(ide_tools::SetCode),
        Box::new(ide_tools::EditCode),
        Box::new(ide_tools::GetSelectedText),
        Box::new(ide_tools::SetSelectedText),
        Box::new(ide_tools::BuildProject),
        Box::new(ide_tools::RunProject),
        Box::new(ide_tools::StopProject),
        Box::new(ide_tools::CreateProjectItem),
        Box::new(ide_tools::RunIdeScript),
        Box::new(ide_tools::GetProjectInfo),
        Box::new(ide_tools::RevertProject),
        Box::new(ide_tools::SaveProject),
        Box::new(ide_tools::GetItemDescription),
        Box::new(ide_tools::ConstantValue),
        Box::new(ide_tools::PropertyValue),
        Box::new(ide_tools::SetDeclaration),
        Box::new(ide_tools::AnalyzeProject),
        Box::new(ide_tools::DebugControl),
        Box::new(agentic_tools::AgenticRun),
        Box::new(agentic_tools::AgenticReload),
        Box::new(format_tools::ScaffoldCodeBlock),
        Box::new(format_tools::LintProjectFile),
        Box::new(doc_tools::SearchDocs::new()),
        Box::new(doc_tools::LookupClass),
        Box::new(doc_tools::ListDocTopics),
        Box::new(cost_tool::EstimateRequestCost),
        Box::new(debug_tools::GetDebugLog),
        Box::new(debug_tools::GetSystemLog),
    ]
}

/// Common helper: send an IDE script and extract the response.
pub fn ide_call(ctx: &ToolContext, script: &str, timeout: Duration) -> ToolResult {
    let ide = match ctx.ide {
        Some(ide) => ide,
        None => {
            return ToolResult::failure(
                "Xojo IDE is not connected. Start the IDE and restart xmcp.",
            );
        }
    };
    match ide.send_and_receive_with_timeout(script, timeout) {
        Err(e) => ToolResult::failure(e),
        Ok(response) => extract_response(&response),
    }
}

/// Common helper: send an IDE script with the default 10s timeout.
pub fn ide_call_default(ctx: &ToolContext, script: &str) -> ToolResult {
    ide_call(ctx, script, Duration::from_secs(10))
}

/// Extract the response value from an IDE JSON response.
pub fn extract_response(response: &Value) -> ToolResult {
    match response.get("response") {
        Some(Value::String(s)) => {
            if s.starts_with("ERROR:") {
                ToolResult::failure(s.as_str())
            } else {
                ToolResult::success(s.as_str())
            }
        }
        Some(other) => ToolResult::success(other.to_string()),
        None => ToolResult::failure(format!(
            "Unexpected response from IDE: {}",
            truncate_for_error(&response.to_string(), 200)
        )),
    }
}

/// Undo the shell escaping of the IDE's `ProjectShellPath`, which puts a
/// backslash before a space, a hyphen and other characters a shell would act
/// on (`/Users/me/My\ App/x\-1.xojo_project`). The file system wants the path
/// without them. A backslash that is part of a file name arrives doubled.
pub fn unescape_shell_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut chars = path.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

/// Get a string argument, returning the default if not present.
pub fn arg_str<'a>(args: &'a HashMap<String, Value>, name: &str, default: &'a str) -> &'a str {
    args.get(name).and_then(|v| v.as_str()).unwrap_or(default)
}

/// Get an integer argument, returning the default if not present.
pub fn arg_i64(args: &HashMap<String, Value>, name: &str, default: i64) -> i64 {
    args.get(name).and_then(|v| v.as_i64()).unwrap_or(default)
}

/// Get a boolean argument, returning the default if not present.
pub fn arg_bool(args: &HashMap<String, Value>, name: &str, default: bool) -> bool {
    args.get(name).and_then(|v| v.as_bool()).unwrap_or(default)
}

/// Cap a string for inclusion in a user-facing error. Clips to `cap` bytes
/// on a UTF-8 char boundary and appends an ellipsis plus the original size.
fn truncate_for_error(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        s.to_string()
    } else {
        let mut end = cap;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}… ({} bytes total)", &s[..end], s.len())
    }
}

#[cfg(test)]
mod tests {
    use super::{all_tools, truncate_for_error, unescape_shell_path};
    use std::collections::HashSet;

    #[test]
    fn a_tool_read_only_mode_blocks_is_never_hinted_read_only() {
        // The hint must not promise less than the enforcement assumes.
        for t in all_tools() {
            if t.mutates() {
                assert!(
                    !t.annotations().read_only,
                    "{} mutates but is hinted read-only",
                    t.name()
                );
            }
        }
    }

    #[test]
    fn a_tool_with_write_args_is_not_hinted_read_only() {
        // Outside read-only mode the write half is reachable, so the hint must
        // say so. Read-only mode re-hints the reduced form itself.
        for t in all_tools() {
            if !t.write_args().is_empty() {
                assert!(
                    !t.annotations().read_only,
                    "{} can write but is hinted read-only",
                    t.name()
                );
            }
        }
    }

    #[test]
    fn write_args_name_real_optional_parameters() {
        // A write argument that is not a parameter gates nothing; a required
        // one would leave the read-only form uncallable.
        for t in all_tools() {
            for arg in t.write_args() {
                let param = t
                    .parameters()
                    .iter()
                    .find(|p| p.name == *arg)
                    .unwrap_or_else(|| panic!("{}: write arg `{arg}` is no parameter", t.name()));
                assert!(
                    !param.required,
                    "{}: write arg `{arg}` is required",
                    t.name()
                );
            }
            assert!(
                !(t.mutates() && !t.write_args().is_empty()),
                "{} is both fully blocked and partly gated",
                t.name()
            );
        }
    }

    #[test]
    fn every_tool_has_a_distinct_title() {
        let mut titles = HashSet::new();
        for t in all_tools() {
            let title = t.annotations().title;
            assert!(!title.is_empty(), "{} has no title", t.name());
            assert!(titles.insert(title), "title {title:?} is used twice");
        }
    }

    #[test]
    fn only_run_ide_script_reaches_the_open_world() {
        let open: Vec<_> = all_tools()
            .into_iter()
            .filter(|t| t.annotations().open_world)
            .map(|t| t.name())
            .collect();
        assert_eq!(open, ["run_ide_script"]);
    }

    #[test]
    fn a_shell_path_loses_its_escapes() {
        assert_eq!(
            unescape_shell_path(r"/Users/me/My\ App/x\-1/A\\B.xojo_project"),
            r"/Users/me/My App/x-1/A\B.xojo_project"
        );
        assert_eq!(unescape_shell_path("/plain/path"), "/plain/path");
        assert_eq!(unescape_shell_path("trailing\\"), "trailing");
    }

    #[test]
    fn short_input_passes_through() {
        assert_eq!(truncate_for_error("hello", 200), "hello");
    }

    #[test]
    fn long_ascii_input_is_clipped() {
        let input = "a".repeat(500);
        let out = truncate_for_error(&input, 200);
        assert!(out.starts_with(&"a".repeat(200)));
        assert!(out.ends_with("… (500 bytes total)"));
    }

    #[test]
    fn clip_lands_on_char_boundary() {
        // 'é' is 2 bytes in UTF-8; place one straddling the cap.
        let mut input = "a".repeat(199);
        input.push('é'); // bytes 199, 200
        input.push_str(&"b".repeat(50));
        let out = truncate_for_error(&input, 200);
        // Cap 200 falls inside the multi-byte char → boundary walked back to 199.
        assert!(out.starts_with(&"a".repeat(199)));
        assert!(out.contains("… ("));
    }
}
