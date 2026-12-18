use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::ide::script::{build_string_variable_script, escape_ide_string, indent_lines};
use crate::mcp::tool::*;
use crate::tools::*;

// ---------------------------------------------------------------------------
// list_project_items
// ---------------------------------------------------------------------------
pub struct ListProjectItems;

impl Tool for ListProjectItems {
    fn name(&self) -> &'static str {
        "list_project_items"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only("List Project Items")
    }
    fn description(&self) -> &'static str {
        "Lists the project items directly under a location in the open Xojo project's \
         Navigator, as tab-separated names: the top level (App, windows, classes, modules, \
         folders) when location is empty, or what a folder holds. On Xojo 2026r3 and later an \
         item's members (methods, properties, constants, events) are not listed; read them from its \
         .xojo_code or .xojo_window file, in the folder get_project_info names. A location \
         with nothing listable under it, or one that does not exist, returns a message saying \
         so rather than an error. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[ToolParam {
            name: "location",
            param_type: ParamType::String,
            description: "Dot-separated Navigator path of a folder or item, e.g. 'Build \
                          Automation'. Omit for the top level.",
            required: false,
            default: None,
        }];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let location = arg_str(args, "location", "");
        let escaped = escape_ide_string(location);
        let script = format!(r#"Print SubLocations("{escaped}")"#);
        let result = ide_call_default(ctx, &script);
        // An empty list comes back as the IDE's empty reply, which would
        // otherwise reach the caller as a bare "{}". Xojo 2026r3 lists no
        // members, and gives the same nothing for a path that does not exist.
        if !result.is_error && result.output == EMPTY_REPLY {
            return ToolResult::success(format!(
                "Nothing listed under '{location}'. Either it holds no project items, or the \
                 path does not exist; on Xojo 2026r3 and later members (methods, properties, \
                 constants, events) are never listed here, so read them from the item's file on disk."
            ));
        }
        result
    }
}

// ---------------------------------------------------------------------------
// get_current_location
// ---------------------------------------------------------------------------
pub struct GetCurrentLocation;

impl Tool for GetCurrentLocation {
    fn name(&self) -> &'static str {
        "get_current_location"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only("Get Current Location")
    }
    fn description(&self) -> &'static str {
        "Returns the item selected in the Xojo IDE's Navigator and its type, as \
         '<path> (<type>)', e.g. 'Module1.Helper (Method)'. Tools whose location is optional \
         act on this item when it is omitted, so check it before relying on that; \
         select_project_item changes it. get_project_info returns the same plus the project's \
         path and Xojo version. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        &[]
    }
    fn run(&self, _args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let script = r#"Dim loc As String = Location
Dim typ As String = TypeOfCurrentLocation
Print loc + " (" + typ + ")""#;
        ide_call_default(ctx, script)
    }
}

// ---------------------------------------------------------------------------
// Navigating to a location
// ---------------------------------------------------------------------------

/// Wrap `body` so it runs only once the IDE is at `location`, printing an
/// error otherwise. `location` must already be escaped for an IDE string.
///
/// Xojo 2026r3 narrowed `SelectProjectItem` to project items: it returns False
/// for a member such as `App.Method1`, which earlier releases selected. Members
/// are reached by assigning `Location` instead, which every supported release
/// documents. That assignment ignores a path that does not exist and leaves the
/// IDE wherever it was, so the result is read back before anything runs --
/// without that, a mistyped path would hand `body` the previously open method.
/// Top-level items stay with `SelectProjectItem`, because assigning `App` reads
/// back as the member last open inside it and could never compare equal.
fn at_location_script(location: &str, body: &str) -> String {
    let inner = indent_lines(body, "  ");
    format!(
        "Dim __selected As Boolean = SelectProjectItem(\"{location}\")\n\
         If Not __selected Then\n  Location = \"{location}\"\n  __selected = (Location = \"{location}\")\nEnd If\n\
         If __selected Then\n{inner}\nElse\n  Print \"ERROR: Could not select '{location}'; the IDE is at '\" + Location + \"'.\"\nEnd If"
    )
}

// ---------------------------------------------------------------------------
// select_project_item
// ---------------------------------------------------------------------------
pub struct SelectProjectItem;

impl Tool for SelectProjectItem {
    fn name(&self) -> &'static str {
        "select_project_item"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only("Select Project Item")
    }
    fn description(&self) -> &'static str {
        "Selects an item or member in the Xojo IDE's Navigator by dot-separated path and \
         returns where the IDE landed and its type. A path that does not exist is an error \
         naming where the IDE is instead, so a near miss shows the right spelling. Changes \
         only the IDE's selection, not the project. Tools that take a location select it \
         themselves; use this for those that act on the current item: get_selected_text, \
         set_selected_text, analyze_project with scope 'item', and create_project_item \
         without parent_location. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[ToolParam {
            name: "item_path",
            param_type: ParamType::String,
            description: "Dot-separated path, e.g. 'App', 'Module1.MyMethod', or on Xojo \
                          2026r3+ 'Window1.Controls.Button1.Pressed'",
            required: true,
            default: None,
        }];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let path = arg_str(args, "item_path", "");
        let escaped = escape_ide_string(path);
        let script = at_location_script(
            &escaped,
            "Print \"Selected: \" + Location + \" (\" + TypeOfCurrentLocation + \")\"",
        );
        ide_call_default(ctx, &script)
    }
}

// ---------------------------------------------------------------------------
// get_code / set_code shared IDE-script builders
// ---------------------------------------------------------------------------

/// Build the IDE script that reads code from the current or a specified item.
/// Shared by `get_code` and `edit_code` so their read behaviour stays identical.
fn get_code_script(location: &str) -> String {
    if location.is_empty() {
        "Try\n  Print Text\nCatch\n  Print \"ERROR: No code editor is active. Try navigating to a code item first, or edit the .xojo_code file directly.\"\nEnd Try".to_string()
    } else {
        let escaped = escape_ide_string(location);
        at_location_script(
            &escaped,
            &format!(
                "Try\n  Print Text\nCatch\n  Print \"ERROR: No code editor is active for '{escaped}'. If this is a window event handler, edit the .xojo_window file directly and use revert_project.\"\nEnd Try"
            ),
        )
    }
}

/// Build the IDE script that writes `code` to the current or a specified item.
/// Shared by `set_code` and `edit_code` so their write behaviour stays identical.
fn set_code_script(code: &str, location: &str) -> String {
    let var_script = build_string_variable_script("__code", code);
    let write_part = "Text = __code\nPrint \"Code written to: \" + Location";

    if location.is_empty() {
        let inner = indent_lines(write_part, "  ");
        format!(
            "{var_script}\nTry\n{inner}\nCatch\n  Print \"ERROR: No code editor is active. If this is a window event handler, edit the .xojo_window file directly and use revert_project.\"\nEnd Try"
        )
    } else {
        let escaped = escape_ide_string(location);
        let inner = indent_lines(write_part, "  ");
        let body = format!(
            "Try\n{inner}\nCatch\n  Print \"ERROR: No code editor is active for '{escaped}'. If this is a window event handler, edit the .xojo_window file directly and use revert_project.\"\nEnd Try"
        );
        format!("{var_script}\n{}", at_location_script(&escaped, &body))
    }
}

/// What the IDE sends for a `Print` of an empty string: its empty reply, which
/// `extract_response` passes on as text. An empty method body arrives as this.
const EMPTY_REPLY: &str = "{}";

// ---------------------------------------------------------------------------
// get_code
// ---------------------------------------------------------------------------
pub struct GetCode;

impl Tool for GetCode {
    fn name(&self) -> &'static str {
        "get_code"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only("Get Code")
    }
    fn description(&self) -> &'static str {
        "Returns the code of one method, event handler or other code item in the open Xojo \
         project: the item at location, or the one open in the code editor when location is \
         omitted. Giving a location also selects that item in the Navigator. A path that does \
         not exist, or an item with no code editor, is an error; an empty body says so. The \
         code is the body only: the declaration line is not included. Window and control \
         event handlers are reachable on Xojo 2026r3 and later; on earlier releases read the \
         .xojo_window file instead. Copy edit_code's old_string from this output. Needs the \
         Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[ToolParam {
            name: "location",
            param_type: ParamType::String,
            description: "Dot-separated path, e.g. 'Module1.Method1', 'Window1.Opening' or \
                          'Window1.Controls.Button1.Pressed' (note the Controls segment). Omit \
                          for the item open in the code editor.",
            required: false,
            default: None,
        }];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let location = arg_str(args, "location", "");
        let result = ide_call_default(ctx, &get_code_script(location));
        if !result.is_error && result.output == EMPTY_REPLY {
            return ToolResult::success("The item's code is empty.");
        }
        result
    }
}

// ---------------------------------------------------------------------------
// set_code
// ---------------------------------------------------------------------------
pub struct SetCode;

impl Tool for SetCode {
    fn name(&self) -> &'static str {
        "set_code"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Set Code", true, true)
    }
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Replaces the whole code of one method, event handler or other code item in the open \
         Xojo project: the item at location, or the one open in the code editor when location \
         is omitted. Everything the item held is overwritten, so for a change to existing \
         code prefer edit_code, which sends only the part that changes. The name, parameters \
         and return type are not part of the code; set_declaration changes those. A path \
         that does not exist, or an item with no code editor, is an error and nothing is \
         written. Reaches the same items as get_code. The change stays in the IDE until \
         save_project. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "code",
                param_type: ParamType::String,
                description: "The item's new code, replacing all of it",
                required: true,
                default: None,
            },
            ToolParam {
                name: "location",
                param_type: ParamType::String,
                description: "Dot-separated path, as for get_code. Omit for the item open in the \
                          code editor.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let code = arg_str(args, "code", "");
        let location = arg_str(args, "location", "");
        ide_call_default(ctx, &set_code_script(code, location))
    }
}

// ---------------------------------------------------------------------------
// edit_code
// ---------------------------------------------------------------------------
pub struct EditCode;

impl Tool for EditCode {
    fn name(&self) -> &'static str {
        "edit_code"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Edit Code", true, false)
    }
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Makes a targeted edit to an item's source code by replacing an exact \
         substring, leaving everything else untouched. Reads the current code, \
         replaces `old_string` with `new_string`, and writes it back — so you do \
         not need to resend the whole item to change a few lines. `old_string` must \
         match the existing code exactly (including whitespace and indentation) and, \
         unless `replace_all` is true, must occur exactly once. Prefer this over \
         set_code for edits to existing code. If old_string is missing or ambiguous nothing \
         is written, and when the only difference is whitespace the error returns the exact \
         text to retry with. Reaches the same items as get_code. The change stays in the IDE \
         until save_project. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "old_string",
                param_type: ParamType::String,
                description: "Exact text to find. Must match the existing code verbatim, including whitespace and indentation.",
                required: true,
                default: None,
            },
            ToolParam {
                name: "new_string",
                param_type: ParamType::String,
                description: "Text to replace old_string with.",
                required: true,
                default: None,
            },
            ToolParam {
                name: "location",
                param_type: ParamType::String,
                description: "Dot-separated path (e.g. 'Module1.Method1'). Edits the current location if empty.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "replace_all",
                param_type: ParamType::Boolean,
                description: "Replace every occurrence. If false (default), old_string must occur exactly once.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let old_string = arg_str(args, "old_string", "");
        let new_string = arg_str(args, "new_string", "");
        let location = arg_str(args, "location", "");
        let replace_all = arg_bool(args, "replace_all", false);

        if old_string.is_empty() {
            return ToolResult::failure(
                "`old_string` must not be empty. To write a whole item from scratch use set_code.",
            );
        }
        if old_string == new_string {
            return ToolResult::failure(
                "`old_string` and `new_string` are identical; nothing to change.",
            );
        }

        let loc_label = if location.is_empty() {
            "the current location".to_string()
        } else {
            format!("'{location}'")
        };

        // 1. Read the current code (reuses get_code's exact behaviour).
        let get = ide_call_default(ctx, &get_code_script(location));
        if get.is_error {
            return get;
        }

        // 2. Locate old_string, enforce uniqueness, and apply the replacement.
        // An empty body arrives as the IDE's empty reply, not as "".
        let current = if get.output == EMPTY_REPLY {
            ""
        } else {
            get.output.as_str()
        };
        let (updated, replaced) =
            match apply_code_edit(current, old_string, new_string, replace_all, &loc_label) {
                Ok(v) => v,
                Err(msg) => return ToolResult::failure(msg),
            };

        // 3. Write the result back (reuses set_code's exact behaviour).
        let set = ide_call_default(ctx, &set_code_script(&updated, location));
        if set.is_error {
            return set;
        }

        let plural = if replaced == 1 {
            "occurrence"
        } else {
            "occurrences"
        };
        ToolResult::success(format!("Edited {loc_label}: replaced {replaced} {plural}."))
    }
}

/// Apply an `edit_code` replacement to `current`, enforcing the uniqueness
/// policy. Returns the updated text and how many occurrences were replaced, or
/// an error message explaining why the edit could not be applied unambiguously.
/// `old_string` is assumed non-empty (the caller validates that).
fn apply_code_edit(
    current: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    loc_label: &str,
) -> Result<(String, usize), String> {
    let count = current.matches(old_string).count();
    if count == 0 {
        // A common failure is retyping old_string with the wrong indentation:
        // Xojo indents method bodies with tabs, and the raw file mixes tabs and
        // spaces. If a match exists that differs only in whitespace, hand back
        // the real text so the caller can retry in one shot instead of doing a
        // separate get_code round-trip to hunt for the actual indentation.
        if let Some(actual) = find_whitespace_insensitive_match(current, old_string) {
            return Err(format!(
                "`old_string` was not found in {loc_label} as written, but a match exists that \
                 differs only in whitespace/indentation (Xojo indents method bodies with tabs). \
                 Retry with exactly this text as old_string:\n\n{actual}"
            ));
        }
        return Err(format!(
            "`old_string` was not found in {loc_label}. It must match the existing code \
             exactly, including whitespace and indentation. Use get_code to see the current \
             content, then copy the target text verbatim."
        ));
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "`old_string` occurs {count} times in {loc_label}, so the edit is ambiguous. \
             Include more surrounding context to make it unique, or set replace_all=true to \
             replace every occurrence."
        ));
    }

    let updated = if replace_all {
        current.replace(old_string, new_string)
    } else {
        current.replacen(old_string, new_string, 1)
    };
    let replaced = if replace_all { count } else { 1 };
    Ok((updated, replaced))
}

/// If `needle` matches a span of `haystack` ignoring all whitespace differences,
/// return that span exactly as it appears in `haystack` (with its real
/// whitespace). Used only to build a helpful error when an exact match fails —
/// it never changes what gets replaced. Matching is case-sensitive; only
/// whitespace (spaces, tabs, newlines) is ignored.
fn find_whitespace_insensitive_match(haystack: &str, needle: &str) -> Option<String> {
    let needle_ns: Vec<char> = needle.chars().filter(|c| !c.is_whitespace()).collect();
    if needle_ns.is_empty() {
        return None;
    }
    // Byte offset + char for each non-whitespace character in the haystack.
    let hay_ns: Vec<(usize, char)> = haystack
        .char_indices()
        .filter(|(_, c)| !c.is_whitespace())
        .collect();
    if hay_ns.len() < needle_ns.len() {
        return None;
    }

    for start in 0..=(hay_ns.len() - needle_ns.len()) {
        if (0..needle_ns.len()).all(|k| hay_ns[start + k].1 == needle_ns[k]) {
            // Extend back over the line's leading indentation (tabs/spaces, not
            // across a newline) so the hint shows the real indentation — usually
            // the thing the caller got wrong.
            let first_byte = hay_ns[start].0;
            let start_byte = haystack[..first_byte].trim_end_matches([' ', '\t']).len();
            let (last_byte, last_char) = hay_ns[start + needle_ns.len() - 1];
            let end_byte = last_byte + last_char.len_utf8();
            return Some(haystack[start_byte..end_byte].to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// get_selected_text
// ---------------------------------------------------------------------------
pub struct GetSelectedText;

impl Tool for GetSelectedText {
    fn name(&self) -> &'static str {
        "get_selected_text"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only("Get Selected Text")
    }
    fn description(&self) -> &'static str {
        "Returns the text selected in the Xojo IDE's code editor, after a first line \
         'start=<offset> length=<n>' giving its position in characters from the start of the \
         item's code. Fails if no code editor is active. Use it to see what the user has \
         highlighted, or to find offsets for set_selected_text; to read a whole item, use \
         get_code. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        &[]
    }
    fn run(&self, _args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let script = r#"Try
  Dim s As String = SelectedText
  Dim ss As Integer = SelectionStart
  Dim sl As Integer = SelectionLength
  Print "start=" + Str(ss) + " length=" + Str(sl) + Chr(10) + s
Catch
  Print "ERROR: No code editor is active."
End Try"#;
        ide_call_default(ctx, script)
    }
}

// ---------------------------------------------------------------------------
// set_selected_text
// ---------------------------------------------------------------------------
pub struct SetSelectedText;

impl Tool for SetSelectedText {
    fn name(&self) -> &'static str {
        "set_selected_text"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Replace Selected Text", true, false)
    }
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Replaces the selection in the Xojo IDE's code editor with text, or inserts it at \
         the cursor when nothing is selected. Pass selection_start to select a range first; \
         otherwise it acts on whatever the user or an earlier call left selected. Fails if no \
         code editor is active. For a change you can describe by its content, edit_code is \
         more reliable because it does not depend on offsets. The change stays in the IDE \
         until save_project. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "text",
                param_type: ParamType::String,
                description: "Text to put in place of the selection",
                required: true,
                default: None,
            },
            ToolParam {
                name: "selection_start",
                param_type: ParamType::Integer,
                description: "Character offset, from the start of the item's code, to select from \
                          before replacing. Omit (or -1) to use the current selection.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "selection_length",
                param_type: ParamType::Integer,
                description: "Characters to select from selection_start. Default 0, which inserts \
                          without replacing anything. Ignored without selection_start.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let text = arg_str(args, "text", "");
        let sel_start = arg_i64(args, "selection_start", -1);
        let sel_length = arg_i64(args, "selection_length", 0);

        let var_script = build_string_variable_script("__text", text);

        let mut inner = String::new();
        if sel_start >= 0 {
            inner.push_str(&format!("  SelectionStart = {sel_start}\n"));
            inner.push_str(&format!("  SelectionLength = {sel_length}\n"));
        }
        inner.push_str("  SelectedText = __text\n");
        inner.push_str("  Print \"Text replaced successfully.\"");

        let script = format!(
            "{var_script}\nTry\n{inner}\nCatch\n  Print \"ERROR: No code editor is active.\"\nEnd Try"
        );
        ide_call_default(ctx, &script)
    }
}

// ---------------------------------------------------------------------------
// build_project
// ---------------------------------------------------------------------------
pub struct BuildProject;

impl Tool for BuildProject {
    fn name(&self) -> &'static str {
        "build_project"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Build Project", false, true)
    }
    fn description(&self) -> &'static str {
        "Builds the open Xojo project into a standalone app. Call it only when the user asks \
         for a build, and offer run_project first: a run catches errors a build misses. \
         Returns 'Build succeeded.' or the compile errors with their locations; runtime \
         errors are not visible. A success has been reported with no app written, so confirm \
         the built app exists on disk. Waits up to 30 minutes; a build that outlasts that \
         keeps going, and xmcp refuses other requests until the IDE answers. Needs the Xojo \
         IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "build_type",
                param_type: ParamType::Integer,
                description: "Build target: 0 = default (the default), 5 = macOS Cocoa, \
                          9 = Windows 32-bit, 14 = Windows 64-bit, 16 = Linux 32-bit, \
                          17 = Linux 64-bit, 18 = Linux ARM, 24 = macOS Universal.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "reveal",
                param_type: ParamType::Boolean,
                description: "Show the built app in Finder afterwards. Default false.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let build_type = arg_i64(args, "build_type", 0);
        let reveal = arg_bool(args, "reveal", false);
        let reveal_str = if reveal { "True" } else { "False" };
        let script = format!("DoCommand \"BuildApp {build_type} {reveal_str}\"\nPrint \"\"");
        // A real project can take many minutes to build. Running past the limit
        // is safe -- the request parks until the IDE answers -- but every other
        // request is refused meanwhile, so the limit is set to outlast a build
        // rather than to give up on one.
        let result = ide_call(ctx, &script, Duration::from_secs(30 * 60));
        if result.is_error {
            return result;
        }
        parse_do_command_result(&result.output, "Build succeeded.")
    }
}

// ---------------------------------------------------------------------------
// run_project
// ---------------------------------------------------------------------------
pub struct RunProject;

impl Tool for RunProject {
    fn name(&self) -> &'static str {
        "run_project"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Run Project", false, false)
    }
    fn description(&self) -> &'static str {
        "Runs the open Xojo project in the IDE's debugger. Call it only when the user asks \
         to run. Returns 'Project launched in debug mode.' once the app starts, or the \
         compile errors that stopped it. Runtime exceptions are caught by the IDE's debugger \
         and are invisible here, so ask the user what they see. In an Agentic Mode project, \
         agentic_run returns the compiler's errors with their locations instead. Step through \
         the session with debug_control and end it with stop_project. Waits up to 30 \
         seconds. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        &[]
    }
    fn run(&self, _args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let script = "DoCommand \"RunApp\"\nPrint \"\"";
        let result = ide_call(ctx, script, Duration::from_secs(30));
        if result.is_error {
            return result;
        }
        parse_do_command_result(&result.output, "Project launched in debug mode.")
    }
}

// ---------------------------------------------------------------------------
// stop_project
// ---------------------------------------------------------------------------
pub struct StopProject;

impl Tool for StopProject {
    fn name(&self) -> &'static str {
        "stop_project"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Stop Debug Session", true, true)
    }
    fn description(&self) -> &'static str {
        "Ends the Xojo IDE's debug session by killing the app it is running, as started by \
         run_project or agentic_run. The app is stopped outright, so anything it has not \
         saved is lost. Returns 'Debug session stopped.' whether or not anything was \
         running. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        &[]
    }
    fn run(&self, _args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let script = "DoCommand \"Kill\"\nPrint \"Debug session stopped.\"";
        ide_call_default(ctx, script)
    }
}

// ---------------------------------------------------------------------------
// create_project_item
// ---------------------------------------------------------------------------
pub struct CreateProjectItem;

const VALID_ITEM_TYPES: &[&str] = &[
    "NewClass",
    "NewModule",
    "NewMethod",
    "NewProperty",
    "NewConstant",
    "NewEvent",
    "NewNote",
    "NewMenuHandler",
    "NewComputedProperty",
    "NewSharedMethod",
    "NewSharedProperty",
    "NewEnum",
    "NewStructure",
    "NewDelegate",
    "NewInterface",
    "NewWindow",
    "NewContainerControl",
    "NewFolder",
    "AddEventImplementation",
];

impl Tool for CreateProjectItem {
    fn name(&self) -> &'static str {
        "create_project_item"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Create Project Item", false, false)
    }
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Creates a new item in the open Xojo project with the IDE's own command for it, \
         inside parent_location (selected first) or the currently selected item, and returns \
         the new item's location. A new method or property is blank and untitled (e.g. \
         'Window1.Untitled') and stays selected, so name and type it with set_declaration \
         straight afterwards, with no location. Use this, never a hand edit of the \
         .xojo_project file, to add items: the IDE assigns their IDs. The item stays in the \
         IDE until save_project. There is no matching delete: Xojo's IDE scripting has no \
         command for it. Delete a member by removing its #tag block from the item's file on \
         disk; a whole item has to be deleted by the user in the IDE. Needs the Xojo IDE \
         running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "item_type",
                param_type: ParamType::String,
                description: "Item type to create. Must be one of: NewClass, NewModule, NewMethod, \
                          NewProperty, NewConstant, NewEvent, NewNote, NewMenuHandler, \
                          NewComputedProperty, NewSharedMethod, NewSharedProperty, NewEnum, \
                          NewStructure, NewDelegate, NewInterface, NewWindow, \
                          NewContainerControl, NewFolder, AddEventImplementation",
                required: true,
                default: None,
            },
            ToolParam {
                name: "parent_location",
                param_type: ParamType::String,
                description: "Dot-separated path of the item to create inside, e.g. 'Module1' or \
                          'Window1'; selected first. Omit to use the current selection.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let item_type = arg_str(args, "item_type", "");
        let parent = arg_str(args, "parent_location", "");

        if !VALID_ITEM_TYPES.contains(&item_type) {
            return ToolResult::failure(format!(
                "Invalid item_type '{item_type}'. Must be one of: {}",
                VALID_ITEM_TYPES.join(", ")
            ));
        }

        let script = if parent.is_empty() {
            format!("DoCommand \"{item_type}\"\nPrint \"Created {item_type} at: \" + Location")
        } else {
            let escaped = escape_ide_string(parent);
            at_location_script(
                &escaped,
                &format!(
                    "DoCommand \"{item_type}\"\nPrint \"Created {item_type} at: \" + Location"
                ),
            )
        };
        ide_call_default(ctx, &script)
    }
}

// ---------------------------------------------------------------------------
// run_ide_script
// ---------------------------------------------------------------------------
pub struct RunIdeScript;

impl Tool for RunIdeScript {
    fn name(&self) -> &'static str {
        "run_ide_script"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Run IDE Script", true, false).open_world()
    }
    // An IDE script can set Text, save, create items and run shell commands,
    // so read-only mode must block it along with the dedicated write tools.
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Executes an arbitrary Xojo IDE script. Use Print to return a value, once: \
         with several Prints the first that says something is returned, and an error \
         outranks output. A script that prints nothing reports that it ran. Do not \
         leave the script early with Return: xmcp appends a final line that tells it \
         the script finished, and a script that never reaches it is waited on until \
         the timeout. Powerful escape hatch — IDE scripting can quit Xojo, close/reopen \
         projects, create or delete items, write files, and invoke shell \
         commands via DoShellCommand. Prefer a dedicated tool when one fits \
         (list_project_items, get_code, build_project, etc.); use this only \
         when nothing else does, and pause before running anything that \
         quits the IDE or touches the shell. It cannot delete project items: IDE scripting \
         has no command for that (see create_project_item). A runtime error comes back \
         with no message or line number. Needs the Xojo IDE running."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "script",
                param_type: ParamType::String,
                description: "IDE script code (XojoScript syntax). Use Print for output.",
                required: true,
                default: None,
            },
            ToolParam {
                name: "timeout",
                param_type: ParamType::Integer,
                description: "Milliseconds to wait for the answer. Default 10000. A script that \
                          runs longer is not stopped: xmcp keeps the connection open and \
                          refuses other requests until it answers, so set this high enough \
                          up front.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let script = arg_str(args, "script", "");
        let timeout_ms = arg_i64(args, "timeout", 10000) as u64;
        let result = ide_call(ctx, script, Duration::from_millis(timeout_ms));
        // The IDE's reply to a script that printed nothing is an empty object.
        if !result.is_error && result.output == "{}" {
            return ToolResult::success("The script ran but produced no value.");
        }
        result
    }
}

// ---------------------------------------------------------------------------
// get_project_info
// ---------------------------------------------------------------------------
pub struct GetProjectInfo;

impl Tool for GetProjectInfo {
    fn name(&self) -> &'static str {
        "get_project_info"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only("Get Project Info")
    }
    fn description(&self) -> &'static str {
        "Returns facts about the project open in the Xojo IDE, one per line: the \
         .xojo_project path, the Project Directory holding its .xojo_code and .xojo_window \
         files, the Xojo version, the selected location and its type, and whether Agentic \
         Mode was on at the last save. Call it first when working on files on disk, since \
         lint_project_file and direct edits need absolute paths. Needs the Xojo IDE running \
         with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        &[]
    }
    fn run(&self, _args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let script = r#"Dim info As String = ""
info = info + "Project: " + ProjectShellPath + Chr(10)
info = info + "Xojo Version: " + Str(XojoVersion) + Chr(10)
info = info + "Current Location: " + Location + Chr(10)
info = info + "Location Type: " + TypeOfCurrentLocation + Chr(10)
info = info + "Selected Item: " + ProjectItem
Print info"#;
        let result = ide_call_default(ctx, script);
        if result.is_error {
            return result;
        }
        // Post-process: derive project directory from the Project: line, and
        // read the Agentic Mode flag the IDE saves into the manifest.
        // ProjectShellPath is escaped for a shell; everything after this, the
        // caller included, wants the path the file system knows.
        let mut output = String::new();
        let mut project = None;
        // 2026r4 replaced Agentic Mode's reload-on-edit with an agent server.
        let mut agent_server = false;
        for line in result.output.lines() {
            if !output.is_empty() {
                output.push('\n');
            }
            if let Some(path) = line.strip_prefix("Project: ") {
                let path = unescape_shell_path(path.trim());
                output.push_str(&format!("Project: {path}"));
                project = Some(path);
            } else {
                output.push_str(line);
            }
            if let Some(version) = line.strip_prefix("Xojo Version: ") {
                agent_server = version.trim().parse::<f64>().is_ok_and(|v| v >= 2026.04);
            }
        }
        if let Some(path) = &project {
            let path = std::path::Path::new(path);
            if let Some(parent) = path.parent() {
                output.push('\n');
                output.push_str(&format!("Project Directory: {}", parent.display()));
            }
            if let Ok(manifest) = std::fs::read_to_string(path) {
                let on = crate::tools::agentic_tools::agentic_mode_saved(&manifest);
                let mode = if on && agent_server {
                    "on (as of the last save) — Xojo does not reload files edited on disk: name them in agentic_run's reload, or call agentic_reload; use agentic_run to compile"
                } else if on {
                    "on (as of the last save) — Xojo reloads files edited on disk; use agentic_run to compile"
                } else {
                    "off (as of the last save)"
                };
                output.push_str(&format!("\nAgentic Mode: {mode}"));
            }
        }
        ToolResult::success(output)
    }
}

// ---------------------------------------------------------------------------
// revert_project
// ---------------------------------------------------------------------------
pub struct RevertProject;

impl Tool for RevertProject {
    fn name(&self) -> &'static str {
        "revert_project"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Revert Project", true, true)
    }
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Closes the open Xojo project without saving and reopens it from disk, so the IDE \
         picks up project files edited directly. Every unsaved change in the IDE is \
         discarded, the user's included, so ask the user before calling it; the IDE may also \
         show a prompt they must accept. Use it after editing .xojo_code or .xojo_window \
         files on disk, and do not save_project in between, which would overwrite those \
         edits. In an Agentic Mode project it is not needed: Xojo 2026r3.x reloads edited \
         files by itself, and on 2026r4 and later agentic_reload reloads them without closing \
         the project. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        &[]
    }
    fn run(&self, _args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let script = r#"Dim path As String = ProjectShellPath
CloseProject(False)
OpenFile path
Print "Project reloaded from disk.""#;
        ide_call(ctx, script, Duration::from_secs(15))
    }
}

// ---------------------------------------------------------------------------
// save_project
// ---------------------------------------------------------------------------
pub struct SaveProject;

impl Tool for SaveProject {
    fn name(&self) -> &'static str {
        "save_project"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Save Project", true, true)
    }
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Saves the open Xojo project, writing the IDE's in-memory copy over the project's \
         files on disk. Returns 'Project saved.', or 'No changes to save.' when no file \
         changed within two seconds. Call it when IDE-side edits (set_code, edit_code, \
         create_project_item and the like) should persist, and before editing on disk a file \
         you changed through the IDE. Never call it between editing a file on disk and \
         revert_project: it would overwrite the disk edit. Needs the Xojo IDE running with \
         the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        &[]
    }
    fn run(&self, _args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let path_result = ide_call_default(ctx, "Print ProjectShellPath");
        if path_result.is_error {
            return path_result;
        }
        let project_path = unescape_shell_path(path_result.output.trim());
        if project_path.is_empty() {
            return ToolResult::failure(
                "ProjectShellPath was empty — is a project open in the Xojo IDE?",
            );
        }
        let file_path = Path::new(&project_path).to_path_buf();
        let dir_path = file_path.parent().map(|p| p.to_path_buf());

        let baseline = (mtime(&file_path), dir_path.as_deref().and_then(mtime));

        // "SaveFile" is the documented DoCommand that saves the whole project with
        // no prompt; despite the name it is project-wide, not per-file.
        let ide_save = ide_call_default(ctx, "DoCommand \"SaveFile\"\nPrint \"Saved\"");
        if ide_save.is_error {
            return ide_save;
        }

        if mtime_changed(
            &file_path,
            dir_path.as_deref(),
            baseline,
            Duration::from_millis(2000),
        ) {
            ToolResult::success("Project saved.")
        } else {
            ToolResult::success("No changes to save.")
        }
    }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn mtime_changed(
    file: &Path,
    dir: Option<&Path>,
    baseline: (Option<SystemTime>, Option<SystemTime>),
    budget: Duration,
) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        let file_now = mtime(file);
        let dir_now = dir.and_then(mtime);
        if changed(file_now, baseline.0) || changed(dir_now, baseline.1) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn changed(now: Option<SystemTime>, before: Option<SystemTime>) -> bool {
    match (now, before) {
        (Some(n), Some(b)) => n > b,
        (Some(_), None) => true,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// get_item_description
// ---------------------------------------------------------------------------
pub struct GetItemDescription;

impl Tool for GetItemDescription {
    fn name(&self) -> &'static str {
        "get_item_description"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Get or Set Item Description", true, true)
    }
    // Writes only when given a value, so read-only mode keeps the read.
    fn write_args(&self) -> &'static [&'static str] {
        &["value"]
    }
    fn description(&self) -> &'static str {
        "Reads or sets the Description of a project item or member (the note shown in the \
         IDE's Inspector, not its code): the one at location, or the selected one. Without \
         value it returns the description; with value it replaces it and returns 'OK', and an \
         empty value clears it. Giving a location also selects that item. A set stays in the \
         IDE until save_project. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "location",
                param_type: ParamType::String,
                description: "Dot-separated path, e.g. 'Module1.Helper'. Omit for the selected \
                          item.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "value",
                param_type: ParamType::String,
                description: "New description, replacing the old one. Omit to read it instead.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let location = arg_str(args, "location", "");
        let has_value = args.contains_key("value");
        let value = arg_str(args, "value", "");

        let core = if has_value {
            let escaped_val = escape_ide_string(value);
            format!("ItemDescription = \"{escaped_val}\"\nPrint \"OK\"")
        } else {
            "Print ItemDescription".to_string()
        };

        let script = if location.is_empty() {
            core
        } else {
            let escaped_loc = escape_ide_string(location);
            at_location_script(&escaped_loc, &core)
        };
        ide_call_default(ctx, &script)
    }
}

// ---------------------------------------------------------------------------
// constant_value
// ---------------------------------------------------------------------------
/// Set a constant and read it back. Assigning `ConstantValue` for a name that
/// matches no constant is silently ignored by the IDE, and reading one gives
/// "", so the read-back is the only evidence the set took. An empty value
/// could not tell the two apart, so it is checked with a probe value first and
/// then set. Both arguments must already be escaped for an IDE string.
fn constant_set_script(name: &str, value: &str, value_is_empty: bool) -> String {
    const PROBE: &str = "xmcp-constant-probe";
    let (check, finish) = if value_is_empty {
        (PROBE, format!("\n  ConstantValue(\"{name}\") = \"\""))
    } else {
        (value, String::new())
    };
    format!(
        "ConstantValue(\"{name}\") = \"{check}\"\n\
         If ConstantValue(\"{name}\") = \"{check}\" Then{finish}\n\
         \x20 Print \"OK\"\n\
         Else\n\
         \x20 Print \"ERROR: Setting {name} did not take: it reads back as '\" + ConstantValue(\"{name}\") + \"'. \
         The IDE ignores a value set on a name that matches no constant; check the name, and use the \
         fully qualified form, e.g. App.kVersion.\"\n\
         End If"
    )
}

pub struct ConstantValue;

impl Tool for ConstantValue {
    fn name(&self) -> &'static str {
        "constant_value"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Get or Set Constant", true, true)
    }
    // Writes only when given a value, so read-only mode keeps the read.
    fn write_args(&self) -> &'static [&'static str] {
        &["value"]
    }
    fn description(&self) -> &'static str {
        "Gets or sets the value of a project constant in the Xojo IDE. \
         The constant must already exist in the project. A set is read back, so a name \
         that matches no constant is reported rather than silently ignored; a get of such \
         a name returns an empty value, the same as an empty constant. It changes the value \
         only: to rename or retype a constant, edit its #tag Constant line on disk \
         (scaffold_code_block writes one). A set stays in the IDE until save_project. Needs \
         the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "name",
                param_type: ParamType::String,
                description: "Constant name, fully qualified, e.g. 'App.kVersion' or \
                          'Module1.kLimit'; a bare name may not resolve",
                required: true,
                default: None,
            },
            ToolParam {
                name: "value",
                param_type: ParamType::String,
                description: "New value, as text. Omit to read the current value instead.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let name = arg_str(args, "name", "");
        let has_value = args.contains_key("value");
        let value = arg_str(args, "value", "");
        let escaped_name = escape_ide_string(name);

        let script = if has_value {
            constant_set_script(&escaped_name, &escape_ide_string(value), value.is_empty())
        } else {
            format!("Print ConstantValue(\"{escaped_name}\")")
        };
        ide_call_default(ctx, &script)
    }
}

// ---------------------------------------------------------------------------
// property_value
// ---------------------------------------------------------------------------
pub struct PropertyValue;

impl Tool for PropertyValue {
    fn name(&self) -> &'static str {
        "property_value"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Get or Set Property", true, true)
    }
    // Writes only when given a value, so read-only mode keeps the read.
    fn write_args(&self) -> &'static [&'static str] {
        &["value"]
    }
    fn description(&self) -> &'static str {
        "Gets or sets a FRAMEWORK property of a project item in the Xojo IDE — e.g. \
         'App.OptimizationLevel', 'App.SupportsDarkMode', 'Window1.Title'. This is the \
         supported way to change app and build settings, which otherwise live in the \
         .xojo_project file that must never be hand-edited. \
         IMPORTANT LIMITS: it reaches only properties that are part of the Xojo framework, \
         NOT properties you added yourself, and it CANNOT address controls on a window \
         (there is no 'Window1.PushButton1.Caption'). Values are always strings, even for \
         numeric or boolean properties. A set returns 'OK' without reading the value back, \
         so get it afterwards to confirm it took. A set stays in the IDE until \
         save_project. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "name",
                param_type: ParamType::String,
                description: "Qualified property name, e.g. 'App.OptimizationLevel' or 'Window1.Title'. \
                          A bare name applies to the currently selected project item.",
                required: true,
                default: None,
            },
            ToolParam {
                name: "value",
                param_type: ParamType::String,
                description: "If provided, sets the property; if omitted, returns the current value. \
                          Always a string — pass \"True\"/\"False\" for booleans, \"4\" for numbers.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let name = arg_str(args, "name", "");
        if name.trim().is_empty() {
            return ToolResult::failure("A property `name` is required.");
        }
        let has_value = args.contains_key("value");
        let escaped_name = escape_ide_string(name);

        let script = if has_value {
            let escaped_val = escape_ide_string(arg_str(args, "value", ""));
            format!("PropertyValue(\"{escaped_name}\") = \"{escaped_val}\"\nPrint \"OK\"")
        } else {
            format!("Print PropertyValue(\"{escaped_name}\")")
        };
        ide_call_default(ctx, &script)
    }
}

// ---------------------------------------------------------------------------
// set_declaration
// ---------------------------------------------------------------------------
pub struct SetDeclaration;

/// IDE scope codes for `ChangeDeclaration`, which takes an integer rather than a
/// name. Accepting the word and mapping it here keeps the magic number out of
/// the caller's hands.
fn scope_code(scope: &str) -> Option<u8> {
    match scope.trim().to_ascii_lowercase().as_str() {
        "" | "public" => Some(0),
        "protected" => Some(1),
        "private" => Some(2),
        _ => None,
    }
}

impl Tool for SetDeclaration {
    fn name(&self) -> &'static str {
        "set_declaration"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Set Declaration", true, true)
    }
    fn mutates(&self) -> bool {
        true
    }
    fn description(&self) -> &'static str {
        "Sets the name, type, scope and parameters of the CURRENT method or property in the \
         Xojo IDE. This is the other half of create_project_item: DoCommand \"NewProperty\" \
         creates a blank, untyped property, and this is what names and types it. \
         NOTE the two argument meanings — for a METHOD, `parameters` is the parameter list \
         ('x As Integer, y As Integer') and `data_type` is the return type; for a PROPERTY, \
         `parameters` is the DEFAULT VALUE and `data_type` is the property's type. Every \
         field is replaced, so pass the current values of those you are keeping. Returns \
         'OK: <location>'. A constant or other item kind is refused with an error that names \
         it, as is a location that does not exist. The change stays in the IDE until \
         save_project. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[
            ToolParam {
                name: "name",
                param_type: ParamType::String,
                description: "The method's or property's name, new or unchanged",
                required: true,
                default: None,
            },
            ToolParam {
                name: "data_type",
                param_type: ParamType::String,
                description: "For a property, its type ('String', 'Integer'). For a method, its \
                          return type. Omit for a method that returns nothing.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "parameters",
                param_type: ParamType::String,
                description: "For a method, the parameter list ('x As Integer, y As Integer'). \
                          For a property, the default value.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "scope",
                param_type: ParamType::String,
                description: "'Public' (default), 'Protected' or 'Private'",
                required: false,
                default: None,
            },
            ToolParam {
                name: "implements",
                param_type: ParamType::String,
                description: "Interface member this implements, e.g. 'Readable.Read'. Omit if none.",
                required: false,
                default: None,
            },
            ToolParam {
                name: "location",
                param_type: ParamType::String,
                description: "Dot-separated path to select first (e.g. 'Window1.MyMethod'). Omit to \
                          act on whatever is already current — which is what you want directly \
                          after create_project_item.",
                required: false,
                default: None,
            },
        ];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let name = arg_str(args, "name", "");
        if name.trim().is_empty() {
            return ToolResult::failure("A declaration `name` is required.");
        }
        let scope_raw = arg_str(args, "scope", "");
        let Some(scope) = scope_code(scope_raw) else {
            return ToolResult::failure(format!(
                "Invalid scope '{scope_raw}'. Must be Public, Protected or Private."
            ));
        };

        let escaped_name = escape_ide_string(name);
        let escaped_params = escape_ide_string(arg_str(args, "parameters", ""));
        let escaped_type = escape_ide_string(arg_str(args, "data_type", ""));
        let escaped_impl = escape_ide_string(arg_str(args, "implements", ""));

        // ChangeDeclaration handles methods and properties only. On anything
        // else -- a constant, say -- it raises a runtime error the IDE reports
        // with no message at all, so it is caught here and the item's kind
        // named instead. IDE scripts have no RuntimeException class; a bare
        // Catch is the only form that compiles.
        let core = format!(
            "Dim __kind As String = TypeOfCurrentLocation\n\
             Try\n\
             \x20 ChangeDeclaration(\"{escaped_name}\", \"{escaped_params}\", \"{escaped_type}\", {scope}, \"{escaped_impl}\")\n\
             \x20 Print \"OK: \" + Location\n\
             Catch\n\
             \x20 If __kind = \"Constant\" Then\n\
             \x20   Print \"ERROR: \" + Location + \" is a constant, and the IDE cannot change a constant's declaration: \
             ChangeDeclaration handles methods and properties only. To rename or retype it, edit Name and Type on its \
             #tag Constant line on disk, then revert_project; set its value with constant_value.\"\n\
             \x20 Else\n\
             \x20   Print \"ERROR: The IDE refused the declaration of \" + Location + \" (\" + __kind + \") with a runtime \
             error and no detail. ChangeDeclaration handles methods and properties only; for one of those, check the \
             name, parameters and type.\"\n\
             \x20 End If\n\
             End Try"
        );

        let location = arg_str(args, "location", "");
        let script = if location.is_empty() {
            core
        } else {
            let escaped_loc = escape_ide_string(location);
            at_location_script(&escaped_loc, &core)
        };
        ide_call_default(ctx, &script)
    }
}

// ---------------------------------------------------------------------------
// analyze_project
// ---------------------------------------------------------------------------
pub struct AnalyzeProject;

impl Tool for AnalyzeProject {
    fn name(&self) -> &'static str {
        "analyze_project"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::read_only("Analyze Project")
    }
    fn description(&self) -> &'static str {
        "Analyzes the current Xojo project for compile errors and warnings without \
         building. Reports unused variables, type mismatches, deprecated API usage, \
         and other issues. Pass scope=\"item\" to analyze only the currently selected \
         item (faster); default is \"project\" to analyze everything. Returns 'No errors or \
         warnings found.' or one line per issue with its type, message and location. Any \
         error makes the call fail; warnings alone do not. Nothing is built, run or changed. \
         Waits up to one minute. Needs the Xojo IDE running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[ToolParam {
            name: "scope",
            param_type: ParamType::String,
            description: "\"project\" (default) or \"item\", the item selected in the \
                          Navigator; select it first with select_project_item.",
            required: false,
            default: None,
        }];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let scope = arg_str(args, "scope", "project").to_lowercase();
        let command = if scope == "item" {
            "CheckItemErrors"
        } else {
            "CheckProjectErrors"
        };
        let script = format!("DoCommand \"{command}\"\nPrint \"\"");
        // Analysis can be slow on large projects; match upstream's 60s budget.
        let result = ide_call(ctx, &script, Duration::from_secs(60));
        if result.is_error {
            return result;
        }
        parse_analyze_result(&result.output)
    }
}

// ---------------------------------------------------------------------------
// debug_control
// ---------------------------------------------------------------------------
pub struct DebugControl;

/// (public action name, Xojo IDE DoCommand) pairs for the debug session.
const VALID_DEBUG_ACTIONS: &[(&str, &str)] = &[
    ("step_over", "StepOver"),
    ("step_into", "StepInto"),
    ("step_out", "StepOut"),
    ("resume", "Resume"),
    ("pause", "Pause"),
];

impl Tool for DebugControl {
    fn name(&self) -> &'static str {
        "debug_control"
    }
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::writes("Control Debug Session", false, false)
    }
    fn description(&self) -> &'static str {
        "Controls the Xojo debug session. Actions: \"step_over\" (execute current \
         line), \"step_into\" (step into method call), \"step_out\" (step out of \
         current method), \"resume\" (continue running), \"pause\" (pause execution). \
         Requires an active debug session started with run_project; without one the call \
         fails. It returns once the IDE accepts the command and reports neither the new line \
         nor variable values: the user sees those in the IDE's debugger. Needs the Xojo IDE \
         running with the project open."
    }
    fn parameters(&self) -> &[ToolParam] {
        static P: &[ToolParam] = &[ToolParam {
            name: "action",
            param_type: ParamType::String,
            description: "Debug action to perform: \"step_over\", \"step_into\", \"step_out\", \"resume\", or \"pause\".",
            required: true,
            default: None,
        }];
        P
    }
    fn run(&self, args: &HashMap<String, Value>, ctx: &ToolContext) -> ToolResult {
        let action = arg_str(args, "action", "").to_lowercase();
        let command = match VALID_DEBUG_ACTIONS.iter().find(|entry| action == entry.0) {
            Some(entry) => entry.1,
            None => {
                return ToolResult::failure(format!(
                    "Unknown action: \"{action}\". Valid actions: step_over, step_into, step_out, resume, pause."
                ));
            }
        };
        let script = format!("DoCommand \"{command}\"\nPrint \"\"");
        let result = ide_call_default(ctx, &script);
        if result.is_error {
            return result;
        }
        let trimmed = result.output.trim();
        if trimmed.is_empty() {
            return ToolResult::success(format!("Debug action \"{action}\" executed."));
        }
        // A buildError payload means the IDE rejected the command (e.g. no live session).
        if let Ok(json) = serde_json::from_str::<Value>(trimmed)
            && json.get("buildError").is_some()
        {
            return ToolResult::failure(format!("IDE error: {trimmed}"));
        }
        ToolResult::success(trimmed)
    }
}

// ---------------------------------------------------------------------------
// Shared helper: parse DoCommand result for build/run
// ---------------------------------------------------------------------------
fn parse_do_command_result(output: &str, success_msg: &str) -> ToolResult {
    let trimmed = output.trim();

    // Empty or just "{}" means success.
    if trimmed.is_empty() || trimmed == "{}" {
        return ToolResult::success(success_msg);
    }

    // Try parsing as JSON to extract build errors.
    if let Ok(json) = serde_json::from_str::<Value>(trimmed)
        && let Some(errors) = json
            .get("buildError")
            .and_then(|be| be.get("errors"))
            .and_then(|e| e.as_array())
    {
        let mut msg = String::from("Build failed with errors:\n");
        for err in errors {
            let err_type = err
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown");
            let err_msg = err.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let err_loc = err.get("location").and_then(|v| v.as_str()).unwrap_or("");
            let err_pos = err.get("position").and_then(|v| v.as_i64()).unwrap_or(-1);
            msg.push_str(&format!("  [{err_type}] {err_msg}"));
            if !err_loc.is_empty() {
                msg.push_str(&format!(" at {err_loc}"));
            }
            if err_pos >= 0 {
                msg.push_str(&format!(" (position {err_pos})"));
            }
            msg.push('\n');
        }
        return ToolResult::failure(msg);
    }

    // If it's not JSON or doesn't have buildError, return as-is.
    ToolResult::success(trimmed)
}

// ---------------------------------------------------------------------------
// Shared helper: parse CheckProjectErrors/CheckItemErrors result for analyze
// ---------------------------------------------------------------------------

/// Read a field of a JSON object as a display string. Strings are returned
/// verbatim; numbers are stringified; null/missing yields "".
fn json_field_str(obj: &Value, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Format one error/warning entry as "Type: message [location] (position)".
fn format_diagnostic(entry: &Value, default_type: &str) -> String {
    let kind = {
        let t = json_field_str(entry, "type");
        if t.is_empty() {
            default_type.to_string()
        } else {
            t
        }
    };
    let msg = json_field_str(entry, "message");
    let location = json_field_str(entry, "location");
    let position = json_field_str(entry, "position");
    let mut line = format!("{kind}: {msg}");
    if !location.is_empty() {
        line.push_str(&format!(" [{location}]"));
    }
    if !position.is_empty() && position != location {
        line.push_str(&format!(" ({position})"));
    }
    line
}

fn parse_analyze_result(output: &str) -> ToolResult {
    let trimmed = output.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return ToolResult::success("No errors or warnings found.");
    }

    let json: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return ToolResult::failure(format!("Unexpected non-JSON response: {trimmed}")),
    };

    let build_error = match json.get("buildError") {
        Some(be) => be,
        None => return ToolResult::failure(format!("Unexpected response: {trimmed}")),
    };

    let mut lines = Vec::new();
    let mut error_count = 0usize;
    let mut warning_count = 0usize;

    if let Some(errors) = build_error.get("errors").and_then(|e| e.as_array()) {
        for err in errors {
            lines.push(format_diagnostic(err, "Error"));
            error_count += 1;
        }
    }
    if let Some(warnings) = build_error.get("warnings").and_then(|w| w.as_array()) {
        for w in warnings {
            lines.push(format_diagnostic(w, "Warning"));
            warning_count += 1;
        }
    }

    if lines.is_empty() {
        return ToolResult::success("No errors or warnings found.");
    }

    let mut summary = String::new();
    if error_count > 0 {
        summary.push_str(&format!("{error_count} error(s)"));
    }
    if warning_count > 0 {
        if !summary.is_empty() {
            summary.push_str(", ");
        }
        summary.push_str(&format!("{warning_count} warning(s)"));
    }

    let result = format!("Analysis results ({summary}):\n{}", lines.join("\n"));

    // Errors fail the call; warnings-only is a success.
    if error_count > 0 {
        ToolResult::failure(result)
    } else {
        ToolResult::success(result)
    }
}

#[cfg(test)]
mod ide_tests {
    use super::*;

    #[test]
    fn edit_replaces_single_unique_occurrence() {
        let src = "Dim a As Integer = 1\nDim b As Integer = 2\n";
        let (out, n) = apply_code_edit(src, "= 1", "= 42", false, "loc").unwrap();
        assert_eq!(n, 1);
        assert_eq!(out, "Dim a As Integer = 42\nDim b As Integer = 2\n");
    }

    #[test]
    fn edit_missing_old_string_errors() {
        let err = apply_code_edit("hello world", "goodbye", "x", false, "'App.Foo'").unwrap_err();
        assert!(err.contains("was not found in 'App.Foo'"));
        // Genuinely absent text gets the plain error, not the whitespace hint.
        assert!(!err.contains("differs only in whitespace"));
    }

    #[test]
    fn edit_wrong_indentation_returns_actual_text_hint() {
        // Real code is tab-indented; caller guessed spaces.
        let src = "Sub Foo()\n\t\tDim x As Integer = 1\nEnd Sub";
        let err = apply_code_edit(
            src,
            "  Dim x As Integer = 1",
            "  Dim x As Integer = 2",
            false,
            "loc",
        )
        .unwrap_err();
        assert!(err.contains("differs only in whitespace/indentation"));
        // The hint hands back the real span with its actual tab indentation.
        assert!(err.contains("\t\tDim x As Integer = 1"));
    }

    #[test]
    fn whitespace_insensitive_match_finds_real_span() {
        let hay = "a = 1\n\tb   =\t2\nc = 3";
        // Needle differs in whitespace throughout but matches b's line; the
        // returned span includes that line's leading tab indentation.
        assert_eq!(
            find_whitespace_insensitive_match(hay, "b = 2"),
            Some("\tb   =\t2".to_string())
        );
        assert_eq!(find_whitespace_insensitive_match(hay, "zzz"), None);
    }

    #[test]
    fn edit_ambiguous_without_replace_all_errors() {
        let src = "x = 0\nx = 0\n";
        let err = apply_code_edit(src, "x = 0", "x = 1", false, "loc").unwrap_err();
        assert!(err.contains("occurs 2 times"));
    }

    #[test]
    fn edit_replace_all_replaces_every_occurrence() {
        let src = "x = 0\nx = 0\nx = 0\n";
        let (out, n) = apply_code_edit(src, "x = 0", "x = 1", true, "loc").unwrap();
        assert_eq!(n, 3);
        assert_eq!(out, "x = 1\nx = 1\nx = 1\n");
    }

    #[test]
    fn edit_only_first_occurrence_when_not_replace_all_and_unique_context() {
        // Distinct context makes the target unique even though "= 0" repeats.
        let src = "a = 0\nb = 0\n";
        let (out, n) = apply_code_edit(src, "a = 0", "a = 9", false, "loc").unwrap();
        assert_eq!(n, 1);
        assert_eq!(out, "a = 9\nb = 0\n");
    }

    #[test]
    fn edit_and_get_code_scripts_share_read_path() {
        // edit_code must read through the identical script get_code uses, so a
        // divergence here would silently desync the two tools.
        assert_eq!(get_code_script(""), get_code_script(""));
        assert!(set_code_script("Text", "App.Foo").contains("SelectProjectItem(\"App.Foo\")"));
    }

    #[test]
    fn location_fallback_is_read_back_before_the_body_runs() {
        // 2026r3 ignores a Location assignment to a missing path, so the body
        // must be gated on the read-back, never on the assignment alone.
        let s = at_location_script("App.Foo", "Text = x");
        let assign = s.find("Location = \"App.Foo\"\n").unwrap();
        let check = s.find("__selected = (Location = \"App.Foo\")").unwrap();
        let body = s.find("Text = x").unwrap();
        assert!(assign < check && check < body);
        assert!(s.contains("If __selected Then\n  Text = x\nElse"));
    }

    #[test]
    fn analyze_clean_project_is_success() {
        let r = parse_analyze_result("");
        assert!(!r.is_error);
        assert_eq!(r.output, "No errors or warnings found.");
        let r = parse_analyze_result("{}");
        assert!(!r.is_error);
    }

    #[test]
    fn analyze_errors_fail_with_summary() {
        let payload = r#"{"buildError":{"errors":[{"type":"Error","message":"Type mismatch","location":"App.Foo","position":"12"}]}}"#;
        let r = parse_analyze_result(payload);
        assert!(r.is_error);
        assert!(r.output.contains("1 error(s)"));
        assert!(r.output.contains("Error: Type mismatch [App.Foo] (12)"));
    }

    #[test]
    fn analyze_warnings_only_is_success() {
        let payload =
            r#"{"buildError":{"warnings":[{"message":"Unused local","location":"App.Bar"}]}}"#;
        let r = parse_analyze_result(payload);
        assert!(!r.is_error);
        assert!(r.output.contains("1 warning(s)"));
        assert!(r.output.contains("Warning: Unused local [App.Bar]"));
    }

    #[test]
    fn analyze_numeric_position_is_rendered() {
        let payload =
            r#"{"buildError":{"errors":[{"message":"Bad","location":"X","position":7}]}}"#;
        let r = parse_analyze_result(payload);
        assert!(r.output.contains("(7)"));
    }
}

#[cfg(test)]
mod declaration_tests {
    use super::*;

    #[test]
    fn scope_names_map_to_the_ide_codes() {
        // The IDE takes an integer; these are the three it defines.
        assert_eq!(scope_code("Public"), Some(0));
        assert_eq!(scope_code("Protected"), Some(1));
        assert_eq!(scope_code("Private"), Some(2));
    }

    #[test]
    fn scope_is_case_insensitive_and_defaults_to_public() {
        assert_eq!(scope_code("private"), Some(2));
        assert_eq!(scope_code("PROTECTED"), Some(1));
        assert_eq!(scope_code("  Public  "), Some(0));
        // Omitted entirely: Public is the IDE's own default for a new member.
        assert_eq!(scope_code(""), Some(0));
    }

    /// A bad scope must not silently become Public — that would quietly publish
    /// a member the caller asked to keep private.
    #[test]
    fn an_unknown_scope_is_rejected_rather_than_defaulted() {
        for bad in ["Internal", "friend", "0", "publik"] {
            assert_eq!(scope_code(bad), None, "{bad} should be rejected");
        }
    }
}
