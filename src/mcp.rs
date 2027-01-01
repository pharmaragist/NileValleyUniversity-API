use crate::{
    atomic_write_json, cache_dir, cookie_file, expand_tilde, lms_data_file, AppError, CookieJar,
    Lms, LmsData, QuizOrExam, Result, ENDPOINTS,
};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::thread;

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
        tool_def(
            "lms_status",
            "Check LMS authentication health, cookie path, and local cache inventory.",
            empty_schema(),
        ),
        tool_def(
            "lms_overview",
            "Fetch a parallel student dashboard snapshot (profile, GPA, announcements, warnings, quizzes, exams, schedule).",
            refresh_schema(),
        ),
        tool_def(
            "lms_search",
            "Search across materials, grades, questions, schedule, quizzes, and exams in a single call.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Case-insensitive search query."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum matches per category (default: 15)."
                    },
                    "refresh": {
                        "type": "boolean",
                        "description": "Bypass local cache before searching."
                    }
                },
                "required": ["query"]
            }),
        ),
        tool_def(
            "lms_refresh_all",
            "Refresh materials, schedule, grades, and questions in parallel and update lms_data.json.",
            empty_schema(),
        ),
        tool_def(
            "lms_cache_clear",
            "Delete all cached LMS JSON files and lms_data.json.",
            empty_schema(),
        ),
        tool_def(
            "lms_download",
            "Download a single material URL or all course materials to disk.",
            json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Single material URL (or relative LMS path) to download."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "Set true to download all materials."
                    },
                    "outdir": {
                        "type": "string",
                        "description": "Output directory (default: ~/Downloads/NVU)."
                    },
                    "workers": {
                        "type": "integer",
                        "description": "Concurrent download workers for bulk downloads (default: 3)."
                    }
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

fn build_overview(lms: &Lms, refresh: bool) -> Result<Value> {
    let (profile, gpa, announcements, warnings, quizzes, exams, schedule) =
        thread::scope(|s| -> Result<_> {
            let p = s.spawn(|| lms.get_profile(refresh));
            let g = s.spawn(|| lms.get_gpa(refresh));
            let a = s.spawn(|| lms.get_announcements(refresh));
            let w = s.spawn(|| lms.get_warnings(refresh));
            let q = s.spawn(|| {
                lms.get_cached::<Vec<QuizOrExam>>("quizzes", "/Quizzes/GetStudentQuizzes", refresh)
            });
            let e = s.spawn(|| {
                lms.get_cached::<Vec<QuizOrExam>>("exams", "/ExamQuiz/GetStudentExams", refresh)
            });
            let sc = s.spawn(|| lms.get_schedule(refresh));
            Ok((
                p.join().map_err(|_| AppError::msg("Profile worker panicked"))??,
                g.join().map_err(|_| AppError::msg("GPA worker panicked"))??,
                a.join().map_err(|_| AppError::msg("Announcements worker panicked"))??,
                w.join().map_err(|_| AppError::msg("Warnings worker panicked"))??,
                q.join().map_err(|_| AppError::msg("Quizzes worker panicked"))??,
                e.join().map_err(|_| AppError::msg("Exams worker panicked"))??,
                sc.join().map_err(|_| AppError::msg("Schedule worker panicked"))??,
            ))
        })?;

    Ok(json!({
        "profile": profile,
        "gpa": gpa,
        "announcements": announcements,
        "warnings_count": warnings.len(),
        "warnings": warnings,
        "quizzes": quizzes,
        "exams": exams,
        "schedule": schedule
    }))
}

fn cache_status() -> Value {
    let cd = cache_dir();
    let mut cached_files = Vec::new();
    if let Ok(entries) = fs::read_dir(&cd) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    cached_files.push(json!({ "name": stem, "bytes": bytes }));
                }
            }
        }
    }
    cached_files.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .cmp(&b.get("name").and_then(Value::as_str))
    });

    let cf = cookie_file();
    let authenticated = CookieJar::load(&cf)
        .map(|jar| Lms::test_session(&jar))
        .unwrap_or(false);

    json!({
        "authenticated": authenticated,
        "cookie_file": cf.display().to_string(),
        "cache_dir": cd.display().to_string(),
        "lms_data_file": lms_data_file().display().to_string(),
        "cached_datasets": cached_files
    })
}

fn json_contains(val: &Value, needle: &str) -> bool {
    match val {
        Value::String(s) => s.to_lowercase().contains(needle),
        Value::Number(n) => n.to_string().contains(needle),
        Value::Array(arr) => arr.iter().any(|v| json_contains(v, needle)),
        Value::Object(map) => map.values().any(|v| json_contains(v, needle)),
        _ => false,
    }
}

fn search_portal(lms: &Lms, query: &str, limit: usize, refresh: bool) -> Result<Value> {
    let needle = query.to_lowercase();
    let limit = limit.clamp(1, 100);

    let (materials, grades, questions, schedule, quizzes, exams) =
        thread::scope(|s| -> Result<_> {
            let m = s.spawn(|| lms.get_materials(refresh));
            let g = s.spawn(|| lms.get_grades(refresh));
            let q = s.spawn(|| lms.get_question_bank(refresh));
            let sc = s.spawn(|| lms.get_schedule(refresh));
            let qz = s.spawn(|| {
                lms.get_cached::<Vec<QuizOrExam>>("quizzes", "/Quizzes/GetStudentQuizzes", refresh)
            });
            let ex = s.spawn(|| {
                lms.get_cached::<Vec<QuizOrExam>>("exams", "/ExamQuiz/GetStudentExams", refresh)
            });
            Ok((
                m.join().map_err(|_| AppError::msg("Materials worker panicked"))??,
                g.join().map_err(|_| AppError::msg("Grades worker panicked"))??,
                q.join().map_err(|_| AppError::msg("Questions worker panicked"))??,
                sc.join().map_err(|_| AppError::msg("Schedule worker panicked"))??,
                qz.join().map_err(|_| AppError::msg("Quizzes worker panicked"))??,
                ex.join().map_err(|_| AppError::msg("Exams worker panicked"))??,
            ))
        })?;

    let mat_hits: Vec<Value> = materials
        .iter()
        .flat_map(|(subj, items)| {
            items.iter().filter(|m| {
                subj.to_lowercase().contains(&needle)
                    || m.file_name.to_lowercase().contains(&needle)
            }).map(move |m| json!({ "subject": subj, "file_name": m.file_name, "type": m.file_type, "download_url": m.download_url }))
        })
        .take(limit)
        .collect();

    let grade_hits: Vec<Value> = grades
        .iter()
        .flat_map(|(subj, items)| {
            items
                .iter()
                .filter(|g| {
                    subj.to_lowercase().contains(&needle)
                        || json_contains(&g.activity_name, &needle)
                })
                .map(move |g| json!({ "subject": subj, "activity": g.activity_name, "grade": g.student_grade, "max": g.activity_grade, "percent": g.student_percent }))
        })
        .take(limit)
        .collect();

    let question_hits: Vec<Value> = questions
        .iter()
        .flat_map(|(subj, items)| {
            items
                .iter()
                .filter(|q| {
                    subj.to_lowercase().contains(&needle)
                        || q.question_text.to_lowercase().contains(&needle)
                        || q.topic.to_lowercase().contains(&needle)
                        || q.chapter.to_lowercase().contains(&needle)
                })
                .map(move |q| json!({ "subject": subj, "question_id": q.question_id, "type": q.question_type, "topic": q.topic, "text": q.question_text }))
        })
        .take(limit)
        .collect();

    let schedule_hits: Vec<Value> = schedule
        .iter()
        .flat_map(|(day, items)| {
            items
                .iter()
                .filter(|e| {
                    day.to_lowercase().contains(&needle)
                        || e.course.to_lowercase().contains(&needle)
                        || e.hall.to_lowercase().contains(&needle)
                        || e.staff.to_lowercase().contains(&needle)
                })
                .map(move |e| json!({ "day": day, "course": e.course, "hall": e.hall, "staff": e.staff, "start": e.start_time, "end": e.end_time }))
        })
        .take(limit)
        .collect();

    let quiz_hits: Vec<Value> = quizzes
        .iter()
        .filter(|q| {
            q.code.to_lowercase().contains(&needle)
                || q.course_name.to_lowercase().contains(&needle)
                || q.quiz_name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(&needle))
        })
        .take(limit)
        .filter_map(|q| serde_json::to_value(q).ok())
        .collect();

    let exam_hits: Vec<Value> = exams
        .iter()
        .filter(|e| {
            e.code.to_lowercase().contains(&needle)
                || e.course_name.to_lowercase().contains(&needle)
                || e.quiz_name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(&needle))
        })
        .take(limit)
        .filter_map(|e| serde_json::to_value(e).ok())
        .collect();

    Ok(json!({
        "query": query,
        "materials": mat_hits,
        "grades": grade_hits,
        "questions": question_hits,
        "schedule": schedule_hits,
        "quizzes": quiz_hits,
        "exams": exam_hits
    }))
}

fn call_tool(lms: &Lms, name: &str, args: &Value) -> Result<String> {
    let refresh = args.get("refresh").and_then(Value::as_bool).unwrap_or(false);

    let json_text = match name {
        "lms_overview" => serde_json::to_string_pretty(&build_overview(lms, refresh)?)?,
        "lms_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::msg("Missing required argument: query"))?;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(15) as usize;
            serde_json::to_string_pretty(&search_portal(lms, query, limit, refresh)?)?
        }
        "lms_refresh_all" => {
            let (materials, schedule, grades, questions) = thread::scope(|s| -> Result<_> {
                let m = s.spawn(|| lms.get_materials(true));
                let sc = s.spawn(|| lms.get_schedule(true));
                let g = s.spawn(|| lms.get_grades(true));
                let q = s.spawn(|| lms.get_question_bank(true));
                Ok((
                    m.join().map_err(|_| AppError::msg("Materials worker panicked"))??,
                    sc.join().map_err(|_| AppError::msg("Schedule worker panicked"))??,
                    g.join().map_err(|_| AppError::msg("Grades worker panicked"))??,
                    q.join().map_err(|_| AppError::msg("Questions worker panicked"))??,
                ))
            })?;
            let summary = json!({
                "materials_subjects": materials.len(),
                "schedule_days": schedule.len(),
                "grades_subjects": grades.len(),
                "questions_subjects": questions.len(),
                "saved_to": lms_data_file().display().to_string()
            });
            atomic_write_json(
                &lms_data_file(),
                &LmsData {
                    materials,
                    schedule,
                    grades,
                    questions,
                },
                None,
            )?;
            serde_json::to_string_pretty(&summary)?
        }
        "lms_download" => {
            let outdir = args
                .get("outdir")
                .and_then(Value::as_str)
                .map(expand_tilde)
                .unwrap_or_else(|| PathBuf::from(crate::home_dir()).join("Downloads/NVU"));
            let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            let workers = args.get("workers").and_then(Value::as_u64).unwrap_or(3) as usize;
            if all {
                let data = lms.get_materials(refresh)?;
                lms.download_materials(&data, &outdir, workers);
                serde_json::to_string_pretty(&json!({
                    "downloaded": "all",
                    "outdir": outdir.join("NV_Materials").display().to_string()
                }))?
            } else if let Some(url) = args.get("url").and_then(Value::as_str) {
                let saved = lms.download_url(url, &outdir)?;
                serde_json::to_string_pretty(&json!({
                    "saved_to": saved.display().to_string()
                }))?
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
        "lms_quizzes" => serde_json::to_string_pretty(&lms.get_cached::<Vec<QuizOrExam>>(
            "quizzes",
            "/Quizzes/GetStudentQuizzes",
            refresh,
        )?)?,
        "lms_exams" => serde_json::to_string_pretty(&lms.get_cached::<Vec<QuizOrExam>>(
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

fn read_resource(lms: &Lms, uri: &str) -> Result<String> {
    match uri {
        "nvu://overview" => call_tool(lms, "lms_overview", &json!({})),
        "nvu://profile" => call_tool(lms, "lms_profile", &json!({})),
        "nvu://gpa" => call_tool(lms, "lms_gpa", &json!({})),
        "nvu://schedule" => call_tool(lms, "lms_schedule", &json!({})),
        "nvu://materials" => call_tool(lms, "lms_materials", &json!({})),
        "nvu://grades" => call_tool(lms, "lms_grades", &json!({})),
        "nvu://questions" => call_tool(lms, "lms_questions", &json!({})),
        "nvu://absence" => call_tool(lms, "lms_absence", &json!({})),
        "nvu://warnings" => call_tool(lms, "lms_warnings", &json!({})),
        "nvu://announcements" => call_tool(lms, "lms_announcements", &json!({})),
        _ => Err(AppError::msg(format!("Unknown resource: {uri}"))),
    }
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
        "messages": [
            {
                "role": "user",
                "content": { "type": "text", "text": text }
            }
        ]
    }))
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

fn require_auth_error(id: Value) -> Value {
    rpc_ok(
        id,
        json!({
            "content": [{
                "type": "text",
                "text": "Not authenticated. Run `nvu-scraper login` in a terminal or set LMS_ID and LMS_KEY."
            }],
            "isError": true
        }),
    )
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
                "capabilities": {
                    "tools": {},
                    "resources": {},
                    "prompts": {}
                },
                "serverInfo": {
                    "name": "nvu-lms",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": list_tools() })),
        "resources/list" => rpc_ok(id, json!({ "resources": list_resources() })),
        "prompts/list" => rpc_ok(id, json!({ "prompts": list_prompts() })),
        "prompts/get" => {
            let name = match params.get("name").and_then(Value::as_str) {
                Some(n) => n,
                None => return Some(rpc_err(id, -32602, "Missing prompt name")),
            };
            let args = params.get("arguments").unwrap_or(&Value::Null);
            match get_prompt(name, args) {
                Ok(res) => rpc_ok(id, res),
                Err(e) => rpc_err(id, -32602, e.to_string()),
            }
        }
        "resources/read" => {
            let uri = match params.get("uri").and_then(Value::as_str) {
                Some(u) => u,
                None => return Some(rpc_err(id, -32602, "Missing resource URI")),
            };
            let Some(client) = lms else {
                return Some(rpc_err(id, -32001, "Not authenticated"));
            };
            match read_resource(client, uri) {
                Ok(text) => rpc_ok(
                    id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": text
                        }]
                    }),
                ),
                Err(e) => rpc_err(id, -32002, e.to_string()),
            }
        }
        "tools/call" => {
            let name = match params.get("name").and_then(Value::as_str) {
                Some(n) => n,
                None => return Some(rpc_err(id, -32602, "Missing tool name")),
            };
            let args = params.get("arguments").unwrap_or(&Value::Null);

            if name == "lms_status" {
                let text = serde_json::to_string_pretty(&cache_status()).unwrap_or_default();
                return Some(rpc_ok(
                    id,
                    json!({ "content": [{ "type": "text", "text": text }] }),
                ));
            }
            if name == "lms_cache_clear" {
                let cd = cache_dir();
                let df = lms_data_file();
                let mut res: Result<()> = Ok(());
                if cd.exists() {
                    res = res.and_then(|_| fs::remove_dir_all(&cd).map_err(AppError::from));
                }
                if df.exists() {
                    res = res.and_then(|_| fs::remove_file(&df).map_err(AppError::from));
                }
                return Some(match res {
                    Ok(()) => rpc_ok(
                        id,
                        json!({ "content": [{ "type": "text", "text": "Cache cleared." }] }),
                    ),
                    Err(e) => rpc_ok(
                        id,
                        json!({ "content": [{ "type": "text", "text": e.to_string() }], "isError": true }),
                    ),
                });
            }

            let Some(client) = lms else {
                return Some(require_auth_error(id));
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
    fn initializes_with_full_capabilities() {
        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" });
        let resp = handle_message(&init, None);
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
