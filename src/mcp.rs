use crate::lms::{
    cache_status, clear_cache, expand_tilde, home_dir, lms_data_file, AppError, Lms, Result,
    DOWNLOAD_CONCURRENCY, ENDPOINTS,
};
use serde_json::{json, Value};
use std::env;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

const PROTOCOL_VERSION: &str = "2024-11-05";

const RESOURCES: &[(&str, &str, &str)] = &[
    ("nvu://overview", "LMS Overview", "Parallel dashboard snapshot of profile, GPA, schedule, announcements, warnings, quizzes, and exams."),
    ("nvu://profile", "Student Profile", "Academic profile, level, hours, GPA, advisor, and warning count."),
    ("nvu://gpa", "GPA Progress", "Semester and cumulative GPA history."),
    ("nvu://schedule", "Weekly Schedule", "Weekly studying schedule grouped by day."),
    ("nvu://materials", "Course Materials", "Course files and links grouped by subject."),
    ("nvu://grades", "Grades Book", "Assignments and quizzes grades grouped by course."),
    ("nvu://questions", "Question Bank", "Question bank questions grouped by course."),
    ("nvu://absence", "Lecture Absence", "Per-lecture attendance and absence records."),
    ("nvu://warnings", "Absence Warnings", "Per-course absence warnings."),
    ("nvu://announcements", "Announcements", "Announcements list and unread counts."),
];

fn empty_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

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
        tool_def("lms_status", "Check LMS authentication health, cookie path, and local cache inventory.", empty_schema()),
        tool_def("lms_overview", "Fetch a parallel student dashboard snapshot (profile, GPA, announcements, warnings, quizzes, exams, schedule).", refresh_schema()),
        tool_def(
            "lms_search",
            "Search across materials, grades, questions, schedule, quizzes, and exams in a single call.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Case-insensitive search query." },
                    "limit": { "type": "integer", "description": "Maximum matches per category (default: 15)." },
                    "refresh": { "type": "boolean", "description": "Bypass local cache before searching." }
                },
                "required": ["query"]
            }),
        ),
        tool_def("lms_refresh_all", "Refresh materials, schedule, grades, and questions in parallel and update lms_data.json.", empty_schema()),
        tool_def("lms_cache_clear", "Delete all cached LMS JSON files and lms_data.json.", empty_schema()),
        tool_def(
            "lms_download",
            "Download a single material URL or all course materials to disk.",
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Single material URL (or relative LMS path) to download." },
                    "all": { "type": "boolean", "description": "Set true to download all materials." },
                    "outdir": { "type": "string", "description": "Output directory (default: ~/Downloads/NVU)." },
                    "workers": { "type": "integer", "description": "Concurrent download workers (default: 3)." }
                }
            }),
        ),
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
                    "subject": { "type": "string", "description": "Optional case-insensitive subject name filter." },
                    "refresh": { "type": "boolean", "description": "Bypass local cache for the question list before fetching answers." }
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
        tools.push(tool_def(
            &format!("lms_{}", ep.cmd.replace('-', "_")),
            ep.description,
            refresh_schema(),
        ));
    }
    tools
}

fn list_resources() -> Vec<Value> {
    RESOURCES
        .iter()
        .map(|(uri, name, desc)| {
            json!({
                "uri": uri,
                "name": name,
                "description": desc,
                "mimeType": "application/json"
            })
        })
        .collect()
}

fn list_prompts() -> Vec<Value> {
    vec![
        json!({
            "name": "study_plan",
            "description": "Build a prioritized study plan using your live schedule, quizzes, exams, and warnings.",
            "arguments": []
        }),
        json!({
            "name": "exam_prep",
            "description": "Create an exam preparation guide for a specific subject using materials, grades, and question bank items.",
            "arguments": [
                {
                    "name": "subject",
                    "description": "Subject code or name substring (e.g. 'pharma' or 'PHM').",
                    "required": true
                }
            ]
        }),
        json!({
            "name": "attendance_check",
            "description": "Analyze absence ratios and warning risks across all courses.",
            "arguments": []
        }),
    ]
}

fn call_tool(lms: &Lms, name: &str, args: &Value) -> Result<String> {
    let refresh = args.get("refresh").and_then(Value::as_bool).unwrap_or(false);

    let json_text = match name {
        "lms_overview" => serde_json::to_string_pretty(&lms.overview(refresh)?)?,
        "lms_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::msg("Missing required argument: query"))?;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(15) as usize;
            serde_json::to_string_pretty(&lms.search(query, limit, refresh)?)?
        }
        "lms_refresh_all" => {
            let data = lms.refresh_all(true)?;
            serde_json::to_string_pretty(&json!({
                "materials_subjects": data.materials.len(),
                "schedule_days": data.schedule.len(),
                "grades_subjects": data.grades.len(),
                "questions_subjects": data.questions.len(),
                "saved_to": lms_data_file().display().to_string()
            }))?
        }
        "lms_download" => {
            let outdir = args
                .get("outdir")
                .and_then(Value::as_str)
                .map(expand_tilde)
                .unwrap_or_else(|| PathBuf::from(home_dir()).join("Downloads/NVU"));
            let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            let workers = args
                .get("workers")
                .and_then(Value::as_u64)
                .unwrap_or(DOWNLOAD_CONCURRENCY as u64) as usize;
            if all {
                let data = lms.get_materials(refresh)?;
                lms.download_materials(&data, &outdir, workers);
                serde_json::to_string_pretty(&json!({
                    "downloaded": "all",
                    "outdir": outdir.join("NV_Materials").display().to_string()
                }))?
            } else if let Some(url) = args.get("url").and_then(Value::as_str) {
                let saved = lms.download_url(url, &outdir)?;
                serde_json::to_string_pretty(&json!({ "saved_to": saved.display().to_string() }))?
            } else {
                return Err(AppError::msg("Provide either `url` or `all: true`."));
            }
        }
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
        "lms_quizzes" => serde_json::to_string_pretty(&lms.get_quizzes(refresh)?)?,
        "lms_exams" => serde_json::to_string_pretty(&lms.get_exams(refresh)?)?,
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

fn read_resource(lms: &Lms, uri: &str) -> Result<String> {
    if !RESOURCES.iter().any(|(u, _, _)| *u == uri) {
        return Err(AppError::msg(format!("Unknown resource: {uri}")));
    }
    let name = uri
        .strip_prefix("nvu://")
        .ok_or_else(|| AppError::msg(format!("Unknown resource: {uri}")))?;
    call_tool(lms, &format!("lms_{name}"), &json!({}))
}

fn get_prompt(name: &str, args: &Value) -> Result<Value> {
    let text = match name {
        "study_plan" => {
            "Call `lms_overview` first, then create a focused weekly study plan prioritizing upcoming quizzes/exams, courses with absence warnings, and any low grades.".to_string()
        }
        "exam_prep" => {
            let subject = args
                .get("subject")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("<subject>");
            format!(
                "Call `lms_search` with query \"{subject}\" and `lms_answers` with subject \"{subject}\". Summarize key topics, list the most relevant materials, highlight weak grade areas, and quiz me with practice questions."
            )
        }
        "attendance_check" => {
            "Call `lms_absence` and `lms_warnings`. Group attendance by course, calculate remaining allowed absences, and flag any course near a warning threshold.".to_string()
        }
        _ => return Err(AppError::msg(format!("Unknown prompt: {name}"))),
    };

    Ok(json!({
        "description": name,
        "messages": [{ "role": "user", "content": { "type": "text", "text": text } }]
    }))
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn tool_text(id: Value, text: String, is_error: bool) -> Value {
    let mut result = json!({ "content": [{ "type": "text", "text": text }] });
    if is_error {
        result["isError"] = json!(true);
    }
    rpc_ok(id, result)
}

pub(crate) fn handle_message(msg: &Value, lms: Option<&Lms>) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str)?;
    let id = msg.get("id").cloned()?;
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let resp = match method {
        "initialize" => rpc_ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {}, "resources": {}, "prompts": {} },
                "serverInfo": { "name": "nvu-lms", "version": env!("CARGO_PKG_VERSION") }
            }),
        ),
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": list_tools() })),
        "resources/list" => rpc_ok(id, json!({ "resources": list_resources() })),
        "prompts/list" => rpc_ok(id, json!({ "prompts": list_prompts() })),
        "prompts/get" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_err(id, -32602, "Missing prompt name"));
            };
            match get_prompt(name, params.get("arguments").unwrap_or(&Value::Null)) {
                Ok(res) => rpc_ok(id, res),
                Err(e) => rpc_err(id, -32602, e.to_string()),
            }
        }
        "resources/read" => {
            let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                return Some(rpc_err(id, -32602, "Missing resource URI"));
            };
            let Some(client) = lms else {
                return Some(rpc_err(id, -32001, "Not authenticated"));
            };
            match read_resource(client, uri) {
                Ok(text) => rpc_ok(
                    id,
                    json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": text }] }),
                ),
                Err(e) => rpc_err(id, -32002, e.to_string()),
            }
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_err(id, -32602, "Missing tool name"));
            };
            let args = params.get("arguments").unwrap_or(&Value::Null);

            if name == "lms_status" {
                let text = serde_json::to_string_pretty(&cache_status()).unwrap_or_default();
                return Some(tool_text(id, text, false));
            }
            if name == "lms_cache_clear" {
                return Some(match clear_cache() {
                    Ok(()) => tool_text(id, "Cache cleared.".to_string(), false),
                    Err(e) => tool_text(id, e.to_string(), true),
                });
            }

            let Some(client) = lms else {
                return Some(tool_text(
                    id,
                    "Not authenticated. Run `nvu-scraper login` in a terminal or set LMS_ID and LMS_KEY.".to_string(),
                    true,
                ));
            };
            match call_tool(client, name, args) {
                Ok(text) => tool_text(id, text, false),
                Err(e) => tool_text(id, e.to_string(), true),
            }
        }
        other => rpc_err(id, -32601, format!("Method not found: {other}")),
    };
    Some(resp)
}

fn connect_lms() -> Option<Lms> {
    Lms::from_saved_session().or_else(|| {
        let id = env::var("LMS_ID").unwrap_or_default();
        let key = env::var("LMS_KEY").unwrap_or_default();
        if id.is_empty() || key.is_empty() {
            None
        } else {
            Lms::connect(&id, &key).ok()
        }
    })
}

pub(crate) fn serve() -> Result<()> {
    let lms = connect_lms();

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
                writeln!(stdout, "{}", rpc_err(Value::Null, -32700, format!("Parse error: {e}")))?;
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

fn write_http_response(stream: &mut std::net::TcpStream, status: &str, content_type: &str, body: &str) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization, Mcp-Session-Id\r\n\
         Access-Control-Allow-Methods: POST, OPTIONS\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, String, Option<String>, Vec<u8>)> {
    use io::Read;
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 65536 {
            return None;
        }
    };

    let head = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.split('?').next().unwrap_or("/").to_string();

    let mut content_len = 0usize;
    let mut auth = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_len = val.parse::<usize>().ok()?;
            } else if key == "authorization" {
                auth = Some(val.to_string());
            }
        }
    }
    if content_len > 10 * 1024 * 1024 {
        return None;
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    Some((method, path, auth, body))
}

pub(crate) fn serve_http(addr: &str) -> Result<()> {
    let listener = std::net::TcpListener::bind(addr)?;
    let token = env::var("MCP_TOKEN").ok().filter(|s| !s.is_empty());
    let mcp_path = env::var("MCP_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/mcp".to_string());
    let lms = connect_lms();

    eprintln!(
        "nvu-lms Streamable HTTP MCP listening on http://{addr}{mcp_path} (auth: {}, lms: {})",
        if token.is_some() { "Bearer MCP_TOKEN" } else if mcp_path != "/mcp" { "secret MCP_PATH" } else { "NONE" },
        if lms.is_some() { "ready" } else { "unauthenticated" }
    );

    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let Some((method, path, auth, body)) = read_http_request(&mut stream) else {
            continue;
        };

        if path == "/health" && method == "GET" {
            let _ = write_http_response(&mut stream, "200 OK", "application/json", r#"{"ok":true}"#);
            continue;
        }
        if path != mcp_path {
            let _ = write_http_response(&mut stream, "404 Not Found", "application/json", r#"{"error":"Not found"}"#);
            continue;
        }
        if method == "OPTIONS" {
            let _ = write_http_response(&mut stream, "204 No Content", "text/plain", "");
            continue;
        }
        if method != "POST" {
            let _ = write_http_response(&mut stream, "405 Method Not Allowed", "application/json", r#"{"error":"Use POST /mcp"}"#);
            continue;
        }
        if let Some(expected) = token.as_deref() {
            let ok = auth.as_deref() == Some(&format!("Bearer {expected}"));
            if !ok {
                let _ = write_http_response(&mut stream, "401 Unauthorized", "application/json", r#"{"error":"Unauthorized"}"#);
                continue;
            }
        }

        let msg: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                let err = rpc_err(Value::Null, -32700, format!("Parse error: {e}")).to_string();
                let _ = write_http_response(&mut stream, "400 Bad Request", "application/json", &err);
                continue;
            }
        };

        match handle_message(&msg, lms.as_ref()) {
            Some(resp) => {
                let _ = write_http_response(&mut stream, "200 OK", "application/json", &resp.to_string());
            }
            None => {
                let _ = write_http_response(&mut stream, "202 Accepted", "text/plain", "");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_with_full_capabilities() {
        let resp = handle_message(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }), None);
        assert_eq!(
            resp.as_ref()
                .and_then(|v| v.pointer("/result/protocolVersion"))
                .and_then(Value::as_str),
            Some(PROTOCOL_VERSION)
        );
        assert!(resp.as_ref().and_then(|v| v.pointer("/result/capabilities/resources")).is_some());
        assert!(resp.as_ref().and_then(|v| v.pointer("/result/capabilities/prompts")).is_some());

        let tools_count = handle_message(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }), None)
            .and_then(|v| v.pointer("/result/tools").and_then(Value::as_array).map(Vec::len))
            .unwrap_or(0);
        assert_eq!(tools_count, 18 + ENDPOINTS.len());

        let res_count = handle_message(&json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }), None)
            .and_then(|v| v.pointer("/result/resources").and_then(Value::as_array).map(Vec::len))
            .unwrap_or(0);
        assert_eq!(res_count, RESOURCES.len());
    }

    #[test]
    fn prompt_get_and_notifications() {
        assert!(handle_message(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), None).is_none());

        let p = handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "prompts/get",
                "params": { "name": "exam_prep", "arguments": { "subject": "PHM" } }
            }),
            None,
        );
        assert!(p
            .as_ref()
            .and_then(|v| v.pointer("/result/messages/0/content/text"))
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("PHM")));
    }

    #[test]
    fn status_tool_works_without_auth() {
        let resp = handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "lms_status" }
            }),
            None,
        );
        assert!(resp
            .as_ref()
            .and_then(|v| v.pointer("/result/content/0/text"))
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("authenticated")));
    }
}
