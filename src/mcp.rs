use crate::{AppError, Lms, Result, ENDPOINTS};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

const PROTOCOL_VERSION: &str = "2024-11-05";

fn refresh_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "refresh": {
                "type": "boolean",
                "description": "Bypass local cache and fetch fresh data from the LMS server."
            }
        }
    })
}

fn tool_def(name: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema
    })
}

fn list_tools() -> Vec<Value> {
    let mut tools = vec![
        tool_def("lms_materials", "List course materials (files and links) grouped by course.", refresh_schema()),
        tool_def("lms_schedule", "Get the weekly studying schedule grouped by day.", refresh_schema()),
        tool_def("lms_grades", "Get assignment and quiz grades grouped by course.", refresh_schema()),
        tool_def("lms_questions", "Get question bank questions grouped by course (without answers).", refresh_schema()),
        tool_def(
            "lms_answers",
            "Fetch question bank answers for a subject (or all subjects).",
            json!({
                "type": "object",
                "properties": {
                    "subject": {
                        "type": "string",
                        "description": "Optional case-insensitive subject name filter."
                    },
                    "refresh": {
                        "type": "boolean",
                        "description": "Bypass local cache for the question list before fetching answers."
                    }
                }
            }),
        ),
        tool_def("lms_profile", "Get student academic profile (level, hours, GPA, advisor, warnings).", refresh_schema()),
        tool_def("lms_gpa", "Get semester and cumulative GPA progress history.", refresh_schema()),
        tool_def("lms_absence", "Get per-lecture attendance and absence records.", refresh_schema()),
        tool_def("lms_warnings", "Get per-course absence warnings.", refresh_schema()),
        tool_def("lms_quizzes", "Get student quizzes with dates, attempts, grades, and status.", refresh_schema()),
        tool_def("lms_exams", "Get student exams with dates, attempts, grades, and status.", refresh_schema()),
        tool_def("lms_announcements", "Get announcements list and unread notification/message counts.", refresh_schema()),
    ];

    for ep in ENDPOINTS {
        let name = format!("lms_{}", ep.cmd.replace('-', "_"));
        tools.push(tool_def(&name, ep.description, refresh_schema()));
    }
    tools
}

fn call_tool(lms: &Lms, name: &str, args: &Value) -> Result<String> {
    let refresh = args.get("refresh").and_then(Value::as_bool).unwrap_or(false);

    let json_text = match name {
        "lms_materials" => serde_json::to_string_pretty(&lms.get_materials(refresh)?)?,
        "lms_schedule" => serde_json::to_string_pretty(&lms.get_schedule(refresh)?)?,
        "lms_grades" => serde_json::to_string_pretty(&lms.get_grades(refresh)?)?,
        "lms_questions" => serde_json::to_string_pretty(&lms.get_question_bank(refresh)?)?,
        "lms_answers" => {
            let mut data = lms.get_question_bank(refresh)?;
            if let Some(sub) = args.get("subject").and_then(Value::as_str) {
                let needle = sub.to_lowercase();
                data.retain(|k, _| k.to_lowercase().contains(&needle));
            }
            if !data.is_empty() {
                lms.fetch_answers(&mut data);
            }
            serde_json::to_string_pretty(&data)?
        }
        "lms_profile" => serde_json::to_string_pretty(&lms.get_profile(refresh)?)?,
        "lms_gpa" => serde_json::to_string_pretty(&lms.get_gpa(refresh)?)?,
        "lms_absence" => serde_json::to_string_pretty(&lms.get_absence(refresh)?)?,
        "lms_warnings" => serde_json::to_string_pretty(&lms.get_warnings(refresh)?)?,
        "lms_quizzes" => serde_json::to_string_pretty(&lms.get_cached::<Vec<crate::QuizOrExam>>(
            "quizzes",
            "/Quizzes/GetStudentQuizzes",
            refresh,
        )?)?,
        "lms_exams" => serde_json::to_string_pretty(&lms.get_cached::<Vec<crate::QuizOrExam>>(
            "exams",
            "/ExamQuiz/GetStudentExams",
            refresh,
        )?)?,
        "lms_announcements" => serde_json::to_string_pretty(&lms.get_announcements(refresh)?)?,
        other => {
            let cmd = other
                .strip_prefix("lms_")
                .map(|s| s.replace('_', "-"))
                .ok_or_else(|| AppError::msg(format!("Unknown tool: {other}")))?;
            let spec = ENDPOINTS
                .iter()
                .find(|e| e.cmd == cmd)
                .ok_or_else(|| AppError::msg(format!("Unknown tool: {other}")))?;
            serde_json::to_string_pretty(&lms.fetch_spec(spec, refresh)?)?
        }
    };
    Ok(json_text)
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

pub fn handle_message(msg: &Value, lms: Option<&Lms>) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str)?;
    let id = msg.get("id").cloned()?;
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let resp = match method {
        "initialize" => rpc_ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "nvu-lms",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": list_tools() })),
        "tools/call" => {
            let name = match params.get("name").and_then(Value::as_str) {
                Some(n) => n,
                None => return Some(rpc_err(id, -32602, "Missing tool name")),
            };
            let args = params.get("arguments").unwrap_or(&Value::Null);
            let Some(client) = lms else {
                return Some(rpc_ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": "Not authenticated. Run `nvu-scraper login` or set LMS_ID and LMS_KEY." }],
                        "isError": true
                    }),
                ));
            };
            match call_tool(client, name, args) {
                Ok(text) => rpc_ok(
                    id,
                    json!({ "content": [{ "type": "text", "text": text }] }),
                ),
                Err(e) => rpc_ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": e.to_string() }],
                        "isError": true
                    }),
                ),
            }
        }
        other => rpc_err(id, -32601, format!("Method not found: {other}")),
    };
    Some(resp)
}

pub fn serve() -> Result<()> {
    let lms = Lms::connect().ok();
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = rpc_err(Value::Null, -32700, format!("Parse error: {e}"));
                writeln!(stdout, "{err}")?;
                stdout.flush()?;
                continue;
            }
        };
        if let Some(resp) = handle_message(&msg, lms.as_ref()) {
            writeln!(stdout, "{resp}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_and_lists_all_tools() {
        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" });
        let resp = handle_message(&init, None);
        assert_eq!(
            resp.as_ref()
                .and_then(|v| v.pointer("/result/protocolVersion"))
                .and_then(Value::as_str),
            Some(PROTOCOL_VERSION)
        );

        let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let tools_resp = handle_message(&list, None);
        let count = tools_resp
            .as_ref()
            .and_then(|v| v.pointer("/result/tools"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        assert_eq!(count, 12 + ENDPOINTS.len());
    }

    #[test]
    fn ignores_notifications() {
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle_message(&note, None).is_none());
    }
}
