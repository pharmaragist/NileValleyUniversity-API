mod mcp;

use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::env;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use ureq::http::{HeaderMap, StatusCode};
use ureq::{Agent, Body};
use url::Url;

const BASE: &str = "https://lms.nv.edu.eg";
const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36";
const ANSWER_CONCURRENCY: usize = 20;
const COURSE_CONCURRENCY: usize = 8;
const DOWNLOAD_CONCURRENCY: usize = 3;
const MAX_REDIRECTS: usize = 10;

#[derive(Debug)]
enum AppError {
    Msg(String),
    Io(io::Error),
    Http(ureq::Error),
    Json(serde_json::Error),
    Url(url::ParseError),
}

impl AppError {
    fn msg(s: impl Into<String>) -> Self {
        Self::Msg(s.into())
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Msg(s) => f.write_str(s),
            Self::Io(e) => write!(f, "{e}"),
            Self::Http(e) => write!(f, "{e}"),
            Self::Json(e) => write!(f, "{e}"),
            Self::Url(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AppError {}

impl From<io::Error> for AppError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<ureq::Error> for AppError {
    fn from(e: ureq::Error) -> Self {
        Self::Http(e)
    }
}
impl From<serde_json::Error> for AppError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}
impl From<url::ParseError> for AppError {
    fn from(e: url::ParseError) -> Self {
        Self::Url(e)
    }
}

type Result<T> = std::result::Result<T, AppError>;

fn lock_queue<T>(m: &Mutex<VecDeque<T>>) -> std::sync::MutexGuard<'_, VecDeque<T>> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn map_bounded<T, R, F>(items: Vec<T>, workers: usize, f: F) -> Vec<R>
where
    T: Send,
    R: Send,
    F: Fn(T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let worker_count = workers.max(1).min(items.len());
    let queue = Mutex::new(VecDeque::from(items));
    let (tx, rx) = mpsc::channel();

    thread::scope(|s| {
        for _ in 0..worker_count {
            let tx = tx.clone();
            let queue = &queue;
            let f = &f;
            s.spawn(move || loop {
                let Some(item) = lock_queue(queue).pop_front() else {
                    break;
                };
                let _ = tx.send(f(item));
            });
        }
    });
    drop(tx);

    rx.into_iter().collect()
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn cookie_file() -> PathBuf {
    home_dir().join(".lms_cookies.json")
}

fn cache_dir() -> PathBuf {
    home_dir().join(".lms_cache")
}

fn lms_data_file() -> PathBuf {
    env::var_os("LMS_DATA_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/state/noon/lms_data.json"))
}

fn atomic_write_bytes(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension(format!(
        "{}.tmp.{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or("data"),
        std::process::id()
    ));

    let write_res = (|| -> io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        if let Some(m) = mode {
            opts.mode(m);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }

    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

fn atomic_write_json<T: Serialize>(path: &Path, data: &T, mode: Option<u32>) -> Result<()> {
    atomic_write_bytes(path, &serde_json::to_vec(data)?, mode)
}

fn read_cache<T: DeserializeOwned>(name: &str) -> Option<T> {
    let data = fs::read(cache_dir().join(format!("{name}.json"))).ok()?;
    serde_json::from_slice(&data).ok()
}

fn write_cache<T: Serialize>(name: &str, data: &T) -> Result<()> {
    atomic_write_json(&cache_dir().join(format!("{name}.json")), data, None)
}

struct EchoGuard;

impl EchoGuard {
    fn disable() -> Self {
        let _ = ProcCommand::new("stty").arg("-echo").status();
        Self
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        let _ = ProcCommand::new("stty").arg("echo").status();
    }
}

fn prompt_line(label: &str, secret: bool) -> Result<String> {
    let mut stderr = io::stderr();
    write!(stderr, "{label}")?;
    stderr.flush()?;

    let mut input = String::new();
    {
        let _guard = secret.then(EchoGuard::disable);
        io::stdin().read_line(&mut input)?;
    }
    if secret {
        writeln!(stderr)?;
    }
    Ok(input.trim().to_string())
}

fn prompt_credentials() -> Result<(String, String)> {
    if !io::stdin().is_terminal() {
        return Err(AppError::msg(
            "Not logged in. Set LMS_ID and LMS_KEY, or run `nvu-scraper login` in a terminal.",
        ));
    }

    eprintln!("Sign in to Nile Valley University LMS");
    let student_id = prompt_line("Student ID: ", false)?;
    let password = prompt_line("Password: ", true)?;
    if student_id.is_empty() || password.is_empty() {
        return Err(AppError::msg("Student ID and password cannot be empty."));
    }
    Ok((student_id, password))
}

fn resolve_credentials(force_prompt: bool) -> Result<(String, String)> {
    if !force_prompt {
        let id = env::var("LMS_ID").unwrap_or_default();
        let key = env::var("LMS_KEY").unwrap_or_default();
        if !id.is_empty() && !key.is_empty() {
            return Ok((id, key));
        }
    }
    prompt_credentials()
}

#[derive(Deserialize)]
struct RawMaterial {
    #[serde(rename = "Code", default)]
    code: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "FileId")]
    file_id: Option<serde_json::Value>,
    #[serde(rename = "FileName", default)]
    file_name: String,
    #[serde(rename = "FileExtension")]
    file_extension: Option<String>,
    #[serde(rename = "FileSize")]
    file_size: Option<serde_json::Value>,
    #[serde(rename = "WeekNumber")]
    week_number: Option<serde_json::Value>,
    #[serde(rename = "Type")]
    kind: Option<i64>,
    #[serde(rename = "FullPath")]
    full_path: Option<String>,
}

#[derive(Deserialize)]
struct RawScheduleItem {
    #[serde(rename = "DayWeek")]
    day_week: i64,
    #[serde(rename = "IntervalId")]
    interval_id: i64,
    #[serde(rename = "IntervalsCount")]
    intervals_count: Option<i64>,
    #[serde(rename = "Code", default)]
    code: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "GroupName")]
    group_name: Option<String>,
    #[serde(rename = "ClassRoomName")]
    class_room_name: Option<String>,
    #[serde(rename = "Staff")]
    staff: Option<String>,
}

#[derive(Deserialize)]
struct RawInterval {
    #[serde(rename = "IntervalId")]
    interval_id: i64,
    #[serde(rename = "TimeFrom", default)]
    time_from: String,
    #[serde(rename = "TimeTo", default)]
    time_to: String,
}

#[derive(Deserialize)]
struct RawGradeCourse {
    #[serde(rename = "Code", default)]
    code: String,
    #[serde(rename = "CourseName", default)]
    course_name: String,
    #[serde(rename = "Data", default)]
    data: Option<Vec<RawGrade>>,
}

#[derive(Deserialize)]
struct RawGrade {
    #[serde(rename = "Type", default)]
    activity_type: serde_json::Value,
    #[serde(rename = "QuizOrAssignName", default)]
    activity_name: serde_json::Value,
    #[serde(rename = "MaxGrade", default)]
    activity_grade: serde_json::Value,
    #[serde(rename = "StudentGrade", default)]
    student_grade: serde_json::Value,
    #[serde(rename = "studentPercent", default)]
    student_percent: serde_json::Value,
    #[serde(rename = "StudentStatus", default)]
    student_status: serde_json::Value,
    #[serde(rename = "AttemptsNo", default)]
    attempts: serde_json::Value,
}

#[derive(Deserialize)]
struct RawCourse {
    #[serde(rename = "CourseId")]
    course_id: serde_json::Value,
    #[serde(rename = "Code", default)]
    code: String,
    #[serde(rename = "CourseName", default)]
    course_name: String,
}

#[derive(Deserialize)]
struct Item1Wrapper<T> {
    #[serde(rename = "Item1")]
    item1: Option<Vec<T>>,
}

#[derive(Deserialize)]
struct RawQuestion {
    #[serde(rename = "QuestionId")]
    question_id: serde_json::Value,
    #[serde(rename = "QuestionName")]
    question_name: Option<String>,
    #[serde(rename = "QuestionTypeName")]
    question_type_name: Option<String>,
    #[serde(rename = "QuestionText")]
    question_text: Option<String>,
    #[serde(rename = "topicName")]
    topic_name: Option<String>,
    #[serde(rename = "ChapterName")]
    chapter_name: Option<String>,
    #[serde(rename = "DefaultMark")]
    default_mark: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawQuestionDetail {
    #[serde(rename = "QuestionAnswer")]
    question_answer: Option<Vec<RawOption>>,
    #[serde(rename = "DefaultMark")]
    default_mark: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawOption {
    #[serde(rename = "OptionText")]
    option_text: Option<String>,
    #[serde(rename = "GradePercentage")]
    grade_percentage: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Material {
    file_id: serde_json::Value,
    file_name: String,
    file_type: String,
    size: String,
    download_url: String,
    week: serde_json::Value,
    is_file: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    external_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScheduleEntry {
    course: String,
    group: String,
    hall: String,
    staff: String,
    start_time: String,
    end_time: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GradeEntry {
    activity_type: serde_json::Value,
    activity_name: serde_json::Value,
    activity_grade: serde_json::Value,
    student_grade: serde_json::Value,
    student_percent: serde_json::Value,
    student_status: serde_json::Value,
    attempts: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct QuestionOption {
    text: String,
    correct: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Question {
    question_id: serde_json::Value,
    question_name: String,
    question_type: String,
    question_text: String,
    topic: String,
    chapter: String,
    default_mark: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<Vec<QuestionOption>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StudentProfile {
    #[serde(rename = "Student_ID", default)]
    student_id: serde_json::Value,
    #[serde(rename = "Student_Name", default)]
    student_name: String,
    #[serde(rename = "Faculty", default)]
    faculty: String,
    #[serde(rename = "Program", default)]
    program: String,
    #[serde(rename = "Level", default)]
    level: Option<i64>,
    #[serde(rename = "TP_Hours", default)]
    completed_hours: Option<f64>,
    #[serde(rename = "RequiredHours", default)]
    required_hours: Option<f64>,
    #[serde(rename = "Genral_Grade", default)]
    general_grade: Option<f64>,
    #[serde(rename = "AbsenceWarningsNo", default)]
    absence_warnings_count: Option<i64>,
    #[serde(rename = "RegisteredCoursesCount", default)]
    registered_courses_count: Option<i64>,
    #[serde(rename = "Suspended_Count", default)]
    suspended_count: Option<i64>,
    #[serde(rename = "Q_count", default)]
    question_count: Option<i64>,
    #[serde(rename = "AcademicGuidance", default)]
    academic_guidance: Option<String>,
    #[serde(rename = "Student_Status2", default)]
    student_status: Option<String>,
    #[serde(rename = "IsBlocked", default)]
    is_blocked: Option<bool>,
    #[serde(rename = "PhotoPath", default)]
    photo_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GpaEntry {
    #[serde(rename = "Year_Semester", default)]
    semester: String,
    #[serde(rename = "SGPA", default)]
    sgpa: Option<f64>,
    #[serde(rename = "CGPA", default)]
    cgpa: Option<f64>,
    #[serde(rename = "Graduate", default)]
    graduate: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AbsenceRecord {
    #[serde(rename = "CourseId", default)]
    course_id: serde_json::Value,
    #[serde(rename = "Code", default)]
    code: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "LectureId", default)]
    lecture_id: serde_json::Value,
    #[serde(rename = "LectureWeek", default)]
    lecture_week: Option<String>,
    #[serde(rename = "LectureDate", default)]
    lecture_date: Option<String>,
    #[serde(rename = "NameEn_distribution", default)]
    distribution: Option<String>,
    #[serde(rename = "IsAbsent", default)]
    is_absent: Option<bool>,
    #[serde(rename = "AbsentRatio", default)]
    absent_ratio: Option<String>,
    #[serde(rename = "LastUpdateFrom", default)]
    last_update_from: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AbsenceWarning {
    #[serde(rename = "CourseId", default)]
    course_id: serde_json::Value,
    #[serde(rename = "Code", default)]
    code: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "LectureId", default)]
    lecture_id: serde_json::Value,
    #[serde(rename = "LectureDate", default)]
    lecture_date: Option<String>,
    #[serde(rename = "NameEn_distribution", default)]
    distribution: Option<String>,
    #[serde(rename = "WarningsNo", default)]
    warnings_count: Option<i64>,
    #[serde(rename = "WarningNum", default)]
    warning_num: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct QuizOrExam {
    #[serde(rename = "Quiz_Id", default)]
    quiz_id: Option<serde_json::Value>,
    #[serde(rename = "QuizName", default)]
    quiz_name: Option<String>,
    #[serde(rename = "CourseId", default)]
    course_id: serde_json::Value,
    #[serde(rename = "Code", default)]
    code: String,
    #[serde(rename = "Name", default)]
    course_name: String,
    #[serde(rename = "StartDate", default)]
    start_date: Option<String>,
    #[serde(rename = "EndDate", default)]
    end_date: Option<String>,
    #[serde(rename = "RemainingTime", default)]
    remaining_time: Option<String>,
    #[serde(rename = "AttemptsNo", default)]
    attempts: Option<i64>,
    #[serde(rename = "Grade", default)]
    grade: Option<f64>,
    #[serde(rename = "MaxGrade", default)]
    max_grade: Option<f64>,
    #[serde(rename = "IsPassed", default)]
    is_passed: Option<i64>,
    #[serde(rename = "IsEnded", default)]
    is_ended: Option<i64>,
    #[serde(rename = "IsStarted", default)]
    is_started: Option<i64>,
    #[serde(rename = "Inprogress", default)]
    in_progress: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AnnouncementsSummary {
    #[serde(rename = "AnnList", default)]
    items: Vec<serde_json::Value>,
    #[serde(rename = "NotificationCount", default)]
    notification_count: i64,
    #[serde(rename = "AnnouncementCount", default)]
    announcement_count: i64,
    #[serde(rename = "MessageCount", default)]
    message_count: i64,
    #[serde(rename = "IsSkip", default)]
    is_skip: bool,
}

type MaterialsMap = BTreeMap<String, Vec<Material>>;
type ScheduleMap = BTreeMap<String, Vec<ScheduleEntry>>;
type GradesMap = BTreeMap<String, Vec<GradeEntry>>;
type QuestionsMap = BTreeMap<String, Vec<Question>>;

#[derive(Debug, Default, Serialize, Deserialize)]
struct LmsData {
    #[serde(default)]
    materials: MaterialsMap,
    #[serde(default)]
    schedule: ScheduleMap,
    #[serde(default)]
    grades: GradesMap,
    #[serde(default)]
    questions: QuestionsMap,
}

#[derive(Default, Clone)]
struct CookieJar {
    map: BTreeMap<String, String>,
}

impl CookieJar {
    fn load(path: &Path) -> Option<Self> {
        let raw = fs::read(path).ok()?;
        let map: BTreeMap<String, String> = serde_json::from_slice(&raw).ok()?;
        Some(Self { map })
    }

    fn save(&self, path: &Path) -> Result<()> {
        atomic_write_json(path, &self.map, Some(0o600))
    }

    fn ingest(&mut self, headers: &HeaderMap) {
        for val in headers.get_all("set-cookie") {
            let Ok(s) = val.to_str() else { continue };
            let Some(pair) = s.split(';').next() else {
                continue;
            };
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let k = k.trim();
            if !k.is_empty() {
                self.map.insert(k.to_string(), v.trim().to_string());
            }
        }
    }

    fn header_string(&self) -> Option<String> {
        if self.map.is_empty() {
            return None;
        }
        Some(
            self.map
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn unescape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        rest = &rest[idx..];
        if let Some(semi) = rest.find(';') {
            let entity = &rest[1..semi];
            let replacement = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = replacement {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

fn compiled_regex<'a>(cell: &'a OnceLock<Regex>, pattern: &str) -> Option<&'a Regex> {
    if let Some(re) = cell.get() {
        return Some(re);
    }
    let re = Regex::new(pattern).ok()?;
    let _ = cell.set(re);
    cell.get()
}

fn parse_hidden_inputs(html: &str) -> HashMap<String, String> {
    static INPUT_RE: OnceLock<Regex> = OnceLock::new();
    static ATTR_RE: OnceLock<Regex> = OnceLock::new();

    let (Some(input_re), Some(attr_re)) = (
        compiled_regex(&INPUT_RE, r"(?is)<input\b([^>]*)>"),
        compiled_regex(
            &ATTR_RE,
            r#"(?is)([a-zA-Z_:][a-zA-Z0-9_.:-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))"#,
        ),
    ) else {
        return HashMap::new();
    };

    let mut hidden = HashMap::new();
    for cap in input_re.captures_iter(html) {
        let mut is_hidden = false;
        let mut name = None;
        let mut value = String::new();

        for ac in attr_re.captures_iter(&cap[1]) {
            let key = ac[1].to_ascii_lowercase();
            let raw_val = ac
                .get(2)
                .or_else(|| ac.get(3))
                .or_else(|| ac.get(4))
                .map(|m| m.as_str())
                .unwrap_or("");
            match key.as_str() {
                "type" if raw_val.eq_ignore_ascii_case("hidden") => is_hidden = true,
                "name" => name = Some(unescape_html(raw_val)),
                "value" => value = unescape_html(raw_val),
                _ => {}
            }
        }

        if is_hidden {
            if let Some(n) = name.filter(|n| !n.is_empty()) {
                hidden.insert(n, value);
            }
        }
    }
    hidden
}

fn safe_name(s: &str) -> String {
    static BAD_RE: OnceLock<Regex> = OnceLock::new();
    let cleaned = match compiled_regex(&BAD_RE, r#"[\\/:*?"<>|\x00-\x1f]+"#) {
        Some(re) => re.replace_all(s, "_").into_owned(),
        None => s.to_string(),
    };
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.to_string()
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn map_ext(ext: &str) -> &str {
    match ext {
        "pdf" => "pdf",
        "pptx" => "pptx",
        "jpg" => "jpg",
        "png" => "png",
        "docx" => "docx",
        "xlsx" => "xlsx",
        "avi" => "mp4",
        "txt" => "txt",
        _ => "",
    }
}

fn value_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn target_name(m: &Material) -> String {
    let base = if m.file_name.is_empty() {
        format!("file_{}", value_to_string(&m.file_id))
    } else {
        m.file_name.clone()
    };
    let mut name = safe_name(&base);
    let ext = map_ext(&m.file_type);
    if !ext.is_empty() && !name.ends_with(&format!(".{ext}")) {
        name.push('.');
        name.push_str(ext);
    }
    name
}

fn dedupe_materials(files: &[Material]) -> Vec<&Material> {
    let mut seen = HashSet::new();
    files
        .iter()
        .filter(|f| seen.insert(target_name(f).to_lowercase()))
        .collect()
}

fn file_bucket(m: &Material) -> &'static str {
    static LAB_RE: OnceLock<Regex> = OnceLock::new();
    let is_lab = compiled_regex(&LAB_RE, r"(?:^|[^a-z])labs?(?:[^a-z]|$)")
        .is_some_and(|re| re.is_match(&m.file_name.to_lowercase()));
    if is_lab { "labs" } else { "lectures" }
}

fn filename_from_headers(headers: &HeaderMap, url: &str) -> String {
    static CD_RE: OnceLock<Regex> = OnceLock::new();
    static FID_RE: OnceLock<Regex> = OnceLock::new();
    static EXT_RE: OnceLock<Regex> = OnceLock::new();

    if let Some(cd) = headers
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
    {
        if let Some(cap) = compiled_regex(&CD_RE, r#"filename\*?=(?:UTF-8'')?["']?([^"';\n]+)"#)
            .and_then(|re| re.captures(cd))
        {
            return safe_name(&percent_decode(&cap[1]));
        }
    }

    let mut fname = compiled_regex(&FID_RE, r"FileId=(\d+)")
        .and_then(|re| re.captures(url))
        .map(|c| format!("file_{}", &c[1]))
        .unwrap_or_else(|| "downloaded_file".to_string());

    if let Some(cap) = compiled_regex(&EXT_RE, r"\.(\w+)$").and_then(|re| re.captures(url)) {
        fname.push('.');
        fname.push_str(&cap[1]);
    }
    safe_name(&fname)
}

fn full_url(url: &str) -> String {
    if url.starts_with("http://") || url.starts_with("https://") {
        url.to_string()
    } else {
        format!("{BASE}{url}")
    }
}

fn stream_body_to_file(body: &mut Body, url: &str, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let tmp = path.with_extension(format!(
        "{}.part",
        path.extension().and_then(|e| e.to_str()).unwrap_or("dl")
    ));

    let res = (|| -> Result<()> {
        let mut reader = body.as_reader();
        let mut file = fs::File::create(&tmp)?;
        let mut buf = [0u8; 64 * 1024];
        let mut total_bytes: u64 = 0;
        let mut head = Vec::with_capacity(100);

        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total_bytes += n as u64;
            if head.len() < 100 {
                let take = (100 - head.len()).min(n);
                head.extend_from_slice(&buf[..take]);
            }
            file.write_all(&buf[..n])?;
        }
        file.flush()?;
        file.sync_all()?;

        if total_bytes < 100 {
            let text = String::from_utf8_lossy(&head);
            if text.contains("SessionError") || text.trim().is_empty() {
                return Err(AppError::msg(format!("Session error downloading {url}")));
            }
        }
        Ok(())
    })();

    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

struct Lms {
    agent: Agent,
    cookie_header: Option<String>,
}

impl Lms {
    fn build_agent(timeout_secs: u64, max_redirects: u32) -> Agent {
        Agent::config_builder()
            .user_agent(UA)
            .timeout_global(Some(Duration::from_secs(timeout_secs)))
            .max_redirects(max_redirects)
            .build()
            .new_agent()
    }

    fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let mut req = self.agent.get(url);
        if let Some(ch) = &self.cookie_header {
            req = req.header("Cookie", ch.as_str());
        }
        Ok(req.call()?.body_mut().read_json::<T>()?)
    }

    fn get_cached<T: Serialize + DeserializeOwned>(
        &self,
        cache_key: &str,
        path: &str,
        refresh: bool,
    ) -> Result<T> {
        if !refresh {
            if let Some(cached) = read_cache(cache_key) {
                return Ok(cached);
            }
        }
        let data: T = self.get_json(&format!("{BASE}{path}"))?;
        write_cache(cache_key, &data)?;
        Ok(data)
    }

    fn post_json<T: DeserializeOwned>(
        &self,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<T> {
        let mut req = self.agent.post(url);
        if let Some(ch) = &self.cookie_header {
            req = req.header("Cookie", ch.as_str());
        }
        let mut resp = match body {
            Some(b) => req.send_json(b)?,
            None => req.send_empty()?,
        };
        Ok(resp.body_mut().read_json::<T>()?)
    }

    fn test_session(cookies: &CookieJar) -> bool {
        let Some(ch) = cookies.header_string() else {
            return false;
        };
        let agent = Self::build_agent(10, MAX_REDIRECTS as u32);
        let resp = agent
            .post(format!("{BASE}/Questions/GetStudentCourses4"))
            .header("Cookie", ch.as_str())
            .send_empty();
        match resp {
            Ok(mut r) if r.status() == StatusCode::OK => r
                .body_mut()
                .read_json::<serde_json::Value>()
                .map(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                .unwrap_or(false),
            _ => false,
        }
    }

    fn login_with_credentials(student_id: &str, password: &str) -> Result<CookieJar> {
        if student_id.is_empty() || password.is_empty() {
            return Err(AppError::msg("Student ID and password are required."));
        }

        // Disable auto-redirect to capture Set-Cookie headers on every hop.
        let agent = Agent::config_builder()
            .user_agent(UA)
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .new_agent();
        let mut jar = CookieJar::default();

        let login_url = format!("{BASE}/login.aspx");
        let mut r = agent.get(&login_url).call()?;
        jar.ingest(r.headers());
        let html = r.body_mut().read_to_string()?;

        let mut form = parse_hidden_inputs(&html);
        form.insert("txtname".into(), student_id.into());
        form.insert("txtPass".into(), password.into());
        form.insert("Button1".into(), "Login".into());
        form.insert("type".into(), "1".into());

        let form_pairs: Vec<(&str, &str)> = form
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let mut req = agent.post(&login_url);
        if let Some(ch) = jar.header_string() {
            req = req.header("Cookie", ch.as_str());
        }
        let mut resp = req.send_form(form_pairs)?;
        jar.ingest(resp.headers());

        let base_url = Url::parse(BASE)?;
        for _ in 0..MAX_REDIRECTS {
            if !matches!(
                resp.status(),
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                break;
            }
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let next_url = base_url.join(loc)?;
            let mut next_req = agent.get(next_url.as_str());
            if let Some(ch) = jar.header_string() {
                next_req = next_req.header("Cookie", ch.as_str());
            }
            resp = next_req.call()?;
            jar.ingest(resp.headers());
        }

        if !Self::test_session(&jar) {
            return Err(AppError::msg(
                "Login failed. Please check your Student ID and password.",
            ));
        }

        jar.save(&cookie_file())?;
        Ok(jar)
    }

    fn connect() -> Result<Self> {
        let agent = Self::build_agent(120, MAX_REDIRECTS as u32);
        if let Some(jar) = CookieJar::load(&cookie_file()) {
            if Self::test_session(&jar) {
                return Ok(Self {
                    agent,
                    cookie_header: jar.header_string(),
                });
            }
        }

        let (student_id, password) = resolve_credentials(false)?;
        eprintln!("Logging in...");
        let jar = Self::login_with_credentials(&student_id, &password)?;
        Ok(Self {
            agent,
            cookie_header: jar.header_string(),
        })
    }

    fn fetch_spec(&self, spec: &EndpointSpec, refresh: bool) -> Result<serde_json::Value> {
        if !refresh {
            if let Some(cached) = read_cache(spec.cache_key) {
                return Ok(cached);
            }
        }
        let url = format!("{BASE}{}", spec.path);
        let data: serde_json::Value = match spec.method {
            HttpMethod::Get => self.get_json(&url)?,
            HttpMethod::PostEmpty => self.post_json(&url, None)?,
        };
        write_cache(spec.cache_key, &data)?;
        Ok(data)
    }

    fn get_profile(&self, refresh: bool) -> Result<Vec<StudentProfile>> {
        self.get_cached("profile", "/Profile/GetStudentAcademicData", refresh)
    }

    fn get_gpa(&self, refresh: bool) -> Result<Vec<GpaEntry>> {
        self.get_cached("gpa", "/GPAProgress/RepoChart_SGPAProgress", refresh)
    }

    fn get_absence(&self, refresh: bool) -> Result<Vec<AbsenceRecord>> {
        self.get_cached("absence", "/SemesterWorks/Report_StudentAllAbs", refresh)
    }

    fn get_warnings(&self, refresh: bool) -> Result<Vec<AbsenceWarning>> {
        self.get_cached("warnings", "/SemesterWorks/Report_StudentWarnings", refresh)
    }

    fn get_announcements(&self, refresh: bool) -> Result<AnnouncementsSummary> {
        self.get_cached("announcements", "/Announcement/GetAnnouncement", refresh)
    }

    fn get_materials(&self, refresh: bool) -> Result<MaterialsMap> {
        if !refresh {
            if let Some(cached) = read_cache("materials") {
                return Ok(cached);
            }
        }

        let items: Vec<RawMaterial> =
            self.get_json(&format!("{BASE}/ELearning/GetStudentElearningCourses"))?;

        let mut result = MaterialsMap::new();
        for item in items {
            let Some(file_id) = item.file_id.filter(|v| {
                !v.is_null() && v != &serde_json::json!(0) && v != &serde_json::json!("")
            }) else {
                continue;
            };
            let course_key = format!("{} - {}", item.code, item.name);
            let ext = item
                .file_extension
                .unwrap_or_default()
                .trim_start_matches('.')
                .to_string();
            let is_file = item.kind == Some(0);
            let external_url = (!is_file)
                .then_some(item.full_path)
                .flatten()
                .filter(|p| p.starts_with("http"));
            let size = item
                .file_size
                .as_ref()
                .map(value_to_string)
                .unwrap_or_default();
            let id_str = value_to_string(&file_id);

            result.entry(course_key).or_default().push(Material {
                file_id,
                file_name: item.file_name,
                file_type: ext,
                size,
                download_url: format!("{BASE}/ELearning/DowloadFile?FileId={id_str}"),
                week: item.week_number.unwrap_or_else(|| serde_json::json!("")),
                is_file,
                external_url,
            });
        }

        write_cache("materials", &result)?;
        Ok(result)
    }

    fn get_schedule(&self, refresh: bool) -> Result<ScheduleMap> {
        if !refresh {
            if let Some(cached) = read_cache("schedule") {
                return Ok(cached);
            }
        }

        let (items, intervals) = thread::scope(|s| -> Result<_> {
            let h1 = s.spawn(|| {
                self.post_json::<Vec<RawScheduleItem>>(
                    &format!("{BASE}/StudentSchedual/Report_StudentTable"),
                    None,
                )
            });
            let h2 = s.spawn(|| {
                self.post_json::<Vec<RawInterval>>(
                    &format!("{BASE}/StudentSchedual/GetAllIntervals"),
                    None,
                )
            });
            let items = h1
                .join()
                .map_err(|_| AppError::msg("Schedule worker panicked"))??;
            let intervals = h2
                .join()
                .map_err(|_| AppError::msg("Intervals worker panicked"))??;
            Ok((items, intervals))
        })?;

        let iv: HashMap<i64, &RawInterval> =
            intervals.iter().map(|i| (i.interval_id, i)).collect();
        let mut result = ScheduleMap::new();

        for item in items {
            let day_name = match item.day_week {
                1 => "Sun",
                2 => "Mon",
                3 => "Tue",
                4 => "Wed",
                5 => "Thu",
                6 => "Fri",
                7 => "Sat",
                _ => "Unknown",
            };
            let end_id = item.interval_id + item.intervals_count.unwrap_or(1) - 1;
            let fmt_iv = |id: i64| {
                iv.get(&id)
                    .map(|i| format!("{}-{}", i.time_from, i.time_to))
                    .unwrap_or_default()
            };

            result
                .entry(day_name.to_string())
                .or_default()
                .push(ScheduleEntry {
                    course: format!("{} - {}", item.code, item.name),
                    group: item.group_name.unwrap_or_default(),
                    hall: item.class_room_name.unwrap_or_default(),
                    staff: item.staff.unwrap_or_default(),
                    start_time: fmt_iv(item.interval_id),
                    end_time: fmt_iv(end_id),
                });
        }

        write_cache("schedule", &result)?;
        Ok(result)
    }

    fn get_grades(&self, refresh: bool) -> Result<GradesMap> {
        if !refresh {
            if let Some(cached) = read_cache("grades") {
                return Ok(cached);
            }
        }

        let courses: Vec<RawGradeCourse> =
            self.post_json(&format!("{BASE}/GradeBook/StudentAssignmentsAndQuizes"), None)?;

        let mut result = GradesMap::new();
        for course in courses {
            let grades: Vec<GradeEntry> = course
                .data
                .unwrap_or_default()
                .into_iter()
                .map(|g| GradeEntry {
                    activity_type: g.activity_type,
                    activity_name: g.activity_name,
                    activity_grade: g.activity_grade,
                    student_grade: g.student_grade,
                    student_percent: g.student_percent,
                    student_status: g.student_status,
                    attempts: g.attempts,
                })
                .collect();
            if !grades.is_empty() {
                result.insert(format!("{} - {}", course.code, course.course_name), grades);
            }
        }

        write_cache("grades", &result)?;
        Ok(result)
    }

    fn get_question_bank(&self, refresh: bool) -> Result<QuestionsMap> {
        if !refresh {
            if let Some(cached) = read_cache("questions") {
                return Ok(cached);
            }
        }

        let courses: Vec<RawCourse> =
            self.post_json(&format!("{BASE}/Questions/GetStudentCourses4"), None)?;

        let fetched = map_bounded(courses, COURSE_CONCURRENCY, |course| {
            let name = format!("{} - {}", course.code, course.course_name);
            let body = serde_json::json!({ "CourseId": course.course_id });
            self.post_json::<Item1Wrapper<RawQuestion>>(
                &format!("{BASE}/Questions/GetStduentQuestions"),
                Some(&body),
            )
            .map(|resp| {
                let questions = resp
                    .item1
                    .unwrap_or_default()
                    .into_iter()
                    .map(|q| Question {
                        question_id: q.question_id,
                        question_name: q.question_name.unwrap_or_default(),
                        question_type: q.question_type_name.unwrap_or_default(),
                        question_text: q.question_text.unwrap_or_default(),
                        topic: q.topic_name.unwrap_or_default(),
                        chapter: q.chapter_name.unwrap_or_default(),
                        default_mark: q.default_mark.unwrap_or_else(|| serde_json::json!(1)),
                        options: None,
                    })
                    .collect::<Vec<_>>();
                (name, questions)
            })
        });

        let mut result = QuestionsMap::new();
        for item in fetched {
            let (name, questions) = item?;
            if !questions.is_empty() {
                result.insert(name, questions);
            }
        }

        write_cache("questions", &result)?;
        Ok(result)
    }

    fn fetch_answers(&self, data: &mut QuestionsMap) {
        let keys: Vec<(String, usize, String)> = data
            .iter()
            .flat_map(|(subj, qs)| {
                qs.iter()
                    .enumerate()
                    .map(move |(idx, q)| (subj.clone(), idx, value_to_string(&q.question_id)))
            })
            .collect();

        let failed = AtomicUsize::new(0);
        let results = map_bounded(keys, ANSWER_CONCURRENCY, |(subj, idx, qid)| {
            let url = format!("{BASE}/Questions/GetSharedQuestionData?QuestionId={qid}");
            match self.get_json::<Item1Wrapper<RawQuestionDetail>>(&url) {
                Ok(wrapper) => {
                    let dl = wrapper.item1.and_then(|v| v.into_iter().next());
                    let (opts, dm) = match dl {
                        Some(d) => (
                            d.question_answer
                                .unwrap_or_default()
                                .into_iter()
                                .map(|o| QuestionOption {
                                    text: o.option_text.unwrap_or_default(),
                                    correct: o.grade_percentage == Some(100.0),
                                })
                                .collect(),
                            d.default_mark,
                        ),
                        None => (Vec::new(), None),
                    };
                    (subj, idx, opts, dm)
                }
                Err(_) => {
                    failed.fetch_add(1, Ordering::Relaxed);
                    (subj, idx, Vec::new(), None)
                }
            }
        });

        for (subj, idx, opts, default_mark) in results {
            if let Some(q) = data.get_mut(&subj).and_then(|v| v.get_mut(idx)) {
                q.options = Some(opts);
                if let Some(dm) = default_mark {
                    q.default_mark = dm;
                }
            }
        }

        let n_failed = failed.load(Ordering::Relaxed);
        if n_failed > 0 {
            eprintln!("Warning: {n_failed} question answer request(s) failed");
        }
    }

    fn download_url(&self, raw_url: &str, outdir: &Path) -> Result<PathBuf> {
        let url = full_url(raw_url);
        let mut req = self.agent.get(&url);
        if let Some(ch) = &self.cookie_header {
            req = req.header("Cookie", ch.as_str());
        }
        let mut resp = req.call()?;
        let fname = filename_from_headers(resp.headers(), &url);
        let path = outdir.join(&fname);
        eprintln!("Downloading {fname}...");
        stream_body_to_file(resp.body_mut(), &url, &path)?;
        eprintln!("Saved to {}", path.display());
        Ok(path)
    }

    fn download_materials(&self, data: &MaterialsMap, outdir: &Path, workers: usize) {
        let root_dir = outdir.join("NV_Materials");
        let mut todo = Vec::new();

        for (subject_name, files) in data {
            let subj_dir = root_dir.join(safe_name(subject_name));
            let lab_dir = subj_dir.join("labs");
            let lec_dir = subj_dir.join("lectures");
            let _ = fs::create_dir_all(&lab_dir);
            let _ = fs::create_dir_all(&lec_dir);

            for f in dedupe_materials(files) {
                let name = target_name(f);
                if !f.is_file {
                    match &f.external_url {
                        Some(ext_url) => eprintln!("LINK {name} -> {ext_url}"),
                        None => eprintln!("NOTE {name}"),
                    }
                    continue;
                }
                let bin_dir = if file_bucket(f) == "labs" {
                    &lab_dir
                } else {
                    &lec_dir
                };
                let path = bin_dir.join(&name);
                if path.exists() {
                    eprintln!("SKIP {name}");
                } else {
                    todo.push((full_url(&f.download_url), path));
                }
            }
        }

        let total = todo.len();
        if total == 0 {
            eprintln!("\nSaved to {}", root_dir.display());
            return;
        }

        let done = AtomicUsize::new(0);
        map_bounded(todo, workers, |(url, path)| {
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let res = (|| -> Result<()> {
                let mut req = self.agent.get(&url);
                if let Some(ch) = &self.cookie_header {
                    req = req.header("Cookie", ch.as_str());
                }
                let mut resp = req.call()?;
                stream_body_to_file(resp.body_mut(), &url, &path)
            })();

            match res {
                Ok(()) => {
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    eprintln!("[{n}/{total}] {fname}");
                }
                Err(e) => eprintln!("  FAILED {fname}: {e}"),
            }
        });

        eprintln!("\nSaved to {}", root_dir.display());
    }
}

enum HttpMethod {
    Get,
    PostEmpty,
}

struct EndpointSpec {
    cmd: &'static str,
    cache_key: &'static str,
    path: &'static str,
    method: HttpMethod,
    description: &'static str,
}

const ENDPOINTS: &[EndpointSpec] = &[
    EndpointSpec {
        cmd: "assignments",
        cache_key: "assignments",
        path: "/Assignment/GetStudentAssignments",
        method: HttpMethod::Get,
        description: "Print student assignments JSON",
    },
    EndpointSpec {
        cmd: "results",
        cache_key: "results",
        path: "/FinalResult/StudentResult",
        method: HttpMethod::Get,
        description: "Print final results JSON",
    },
    EndpointSpec {
        cmd: "exam-schedule",
        cache_key: "exam_schedule",
        path: "/StudentExamSchedual/RepoData_StudentExamSchedule",
        method: HttpMethod::Get,
        description: "Print exam schedule JSON",
    },
    EndpointSpec {
        cmd: "course-history",
        cache_key: "course_history",
        path: "/CourseHistory/Report_StudentRegistrationHistory",
        method: HttpMethod::Get,
        description: "Print full registration & GPA history JSON",
    },
    EndpointSpec {
        cmd: "course-specs",
        cache_key: "course_specs",
        path: "/CoursesSpecs/GetStudentQuality",
        method: HttpMethod::Get,
        description: "Print course specifications JSON",
    },
    EndpointSpec {
        cmd: "meetings",
        cache_key: "meetings",
        path: "/QriibStudentMeeting/GetStudentMeeting",
        method: HttpMethod::Get,
        description: "Print online course meetings JSON",
    },
    EndpointSpec {
        cmd: "discussions",
        cache_key: "discussions",
        path: "/Discussion/GetCourseOfUser",
        method: HttpMethod::Get,
        description: "Print course discussions JSON",
    },
    EndpointSpec {
        cmd: "financial",
        cache_key: "financial",
        path: "/Financial/StudentStatmentNew",
        method: HttpMethod::Get,
        description: "Print student financial statement JSON",
    },
    EndpointSpec {
        cmd: "payments",
        cache_key: "payments",
        path: "/StudentFinancial/StudentPermissionsArchieve",
        method: HttpMethod::Get,
        description: "Print payment permissions archive JSON",
    },
    EndpointSpec {
        cmd: "bank-types",
        cache_key: "bank_types",
        path: "/StudentBalanceRequest/BankTypes",
        method: HttpMethod::Get,
        description: "Print supported payment bank types JSON",
    },
    EndpointSpec {
        cmd: "documents",
        cache_key: "documents",
        path: "/Documents/DocumentRequestList",
        method: HttpMethod::Get,
        description: "Print document requests archive JSON",
    },
    EndpointSpec {
        cmd: "document-services",
        cache_key: "document_services",
        path: "/Documents/DocumentServicesList",
        method: HttpMethod::Get,
        description: "Print available document services JSON",
    },
    EndpointSpec {
        cmd: "surveys",
        cache_key: "surveys",
        path: "/StudentQuestionnaire/StudentQuestionnaireList",
        method: HttpMethod::Get,
        description: "Print student surveys JSON",
    },
    EndpointSpec {
        cmd: "questionnaires",
        cache_key: "questionnaires",
        path: "/Questionnaire/GetQuestionnaireSubjects",
        method: HttpMethod::Get,
        description: "Print course questionnaire subjects JSON",
    },
    EndpointSpec {
        cmd: "military",
        cache_key: "military",
        path: "/MilitaryServices/StudentMilitaryServiceList",
        method: HttpMethod::Get,
        description: "Print military service courses & uniform sizes JSON",
    },
    EndpointSpec {
        cmd: "support",
        cache_key: "support",
        path: "/Support/GetSupportTickets",
        method: HttpMethod::Get,
        description: "Print support tickets JSON",
    },
    EndpointSpec {
        cmd: "videos",
        cache_key: "videos",
        path: "/Videos/GetStaffVideos",
        method: HttpMethod::Get,
        description: "Print staff tutorial videos JSON",
    },
    EndpointSpec {
        cmd: "placements",
        cache_key: "placements",
        path: "/PlacementStudent/GetStudentPlacements",
        method: HttpMethod::Get,
        description: "Print placement tests JSON",
    },
    EndpointSpec {
        cmd: "desires",
        cache_key: "desires",
        path: "/Desires/GetStudentDesires",
        method: HttpMethod::Get,
        description: "Print department desires JSON",
    },
    EndpointSpec {
        cmd: "events-today",
        cache_key: "events_today",
        path: "/Announcement/GetTodayEvents",
        method: HttpMethod::Get,
        description: "Print today's calendar events JSON",
    },
    EndpointSpec {
        cmd: "event-types",
        cache_key: "event_types",
        path: "/Announcement/GetEventsTypes",
        method: HttpMethod::Get,
        description: "Print calendar event types JSON",
    },
    EndpointSpec {
        cmd: "student-files",
        cache_key: "student_files",
        path: "/Profile/StudentFiles",
        method: HttpMethod::Get,
        description: "Print uploaded student files JSON",
    },
    EndpointSpec {
        cmd: "student-data",
        cache_key: "student_data",
        path: "/Profile/GetStudentData_StudentsAffairs",
        method: HttpMethod::Get,
        description: "Print student affairs contact data JSON",
    },
    EndpointSpec {
        cmd: "messages-online",
        cache_key: "messages_online",
        path: "/Messages/GetStudentOnlineMess",
        method: HttpMethod::PostEmpty,
        description: "Print online messaging contacts JSON",
    },
];

fn find_endpoint(cmd: &str) -> Option<&'static EndpointSpec> {
    ENDPOINTS.iter().find(|e| e.cmd == cmd)
}

enum Command {
    Help,
    Login,
    Logout,
    Mcp,
    CacheClear,
    LmsData,
    Materials,
    Schedule,
    Grades,
    Questions,
    Answers { sub: Option<String> },
    Profile,
    Gpa,
    Absence,
    Warnings,
    Quizzes,
    Exams,
    Announcements,
    Endpoint(&'static EndpointSpec),
    Download {
        all: bool,
        url: Option<String>,
        outdir: PathBuf,
        workers: usize,
    },
}

fn print_usage() {
    eprintln!("Usage: nvu-scraper <command> [options]");
    eprintln!();
    eprintln!("Auth & Server:");
    eprintln!("  login           Sign in interactively with Student ID and password");
    eprintln!("  logout          Remove saved session cookies");
    eprintln!("  mcp             Run stdio MCP server exposing all LMS endpoints as tools");
    eprintln!();
    eprintln!("Core commands:");
    eprintln!("  lms-data        Fetch core data (materials, schedule, grades, questions) -> lms_data.json");
    eprintln!("  materials       Print materials JSON");
    eprintln!("  schedule        Print schedule JSON");
    eprintln!("  grades          Print grades JSON");
    eprintln!("  questions       Print question bank JSON (no answers)");
    eprintln!("  answers [--sub] Fetch answers for questions (optionally filter by subject)");
    eprintln!("  profile         Print student academic profile JSON");
    eprintln!("  gpa             Print semester/cumulative GPA progress JSON");
    eprintln!("  absence         Print lecture absence records JSON");
    eprintln!("  warnings        Print absence warnings JSON");
    eprintln!("  quizzes         Print student quizzes JSON");
    eprintln!("  exams           Print student exams JSON");
    eprintln!("  announcements   Print announcements & unread counts JSON");
    eprintln!("  cache clear     Clear cached data");
    eprintln!("  download [dir]  Download materials to directory");
    eprintln!();
    eprintln!("More endpoints:");
    for ep in ENDPOINTS {
        eprintln!("  {:<17} {}", ep.cmd, ep.description);
    }
    eprintln!();
    eprintln!("Options:");
    eprintln!("  --refresh       Force refresh from server");
    eprintln!("  --sub NAME      Filter by subject name (answers only)");
    eprintln!("  --all           Download all materials (download only)");
    eprintln!("  --url URL       Download a single URL (download only)");
    eprintln!("  --dist DIR      Output directory (download only)");
    eprintln!("  --workers N     Concurrent download workers (default: {DOWNLOAD_CONCURRENCY})");
}

fn expand_tilde(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix("~/") {
        home_dir().join(rest)
    } else if s == "~" {
        home_dir()
    } else {
        PathBuf::from(s)
    }
}

fn parse_args(args: &[String]) -> Result<(Command, bool)> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        return Ok((Command::Help, false));
    }

    let cmd_str = args[0].as_str();
    let rest = &args[1..];
    let refresh = rest.iter().any(|a| a == "--refresh")
        || env::var("LMS_REFRESH").ok().as_deref() == Some("1");

    let cmd = match cmd_str {
        "login" => Command::Login,
        "logout" => Command::Logout,
        "mcp" => Command::Mcp,
        "cache" => match rest.first().map(String::as_str) {
            Some("clear") => Command::CacheClear,
            _ => return Err(AppError::msg("Usage: nvu-scraper cache clear")),
        },
        "lms-data" => Command::LmsData,
        "materials" => Command::Materials,
        "schedule" => Command::Schedule,
        "grades" => Command::Grades,
        "questions" => Command::Questions,
        "profile" => Command::Profile,
        "gpa" => Command::Gpa,
        "absence" => Command::Absence,
        "warnings" => Command::Warnings,
        "quizzes" => Command::Quizzes,
        "exams" => Command::Exams,
        "announcements" => Command::Announcements,
        other if find_endpoint(other).is_some() => match find_endpoint(other) {
            Some(spec) => Command::Endpoint(spec),
            None => return Err(AppError::msg(format!("Unknown command: {other}"))),
        },
        "answers" => {
            let mut sub = None;
            let mut it = rest.iter();
            while let Some(arg) = it.next() {
                match arg.as_str() {
                    "--sub" => sub = Some(it.next().ok_or_else(|| AppError::msg("Missing value for --sub"))?.clone()),
                    "--refresh" => {}
                    other => return Err(AppError::msg(format!("Unknown option: {other}"))),
                }
            }
            Command::Answers { sub }
        }
        "download" => {
            let mut all = false;
            let mut url = None;
            let mut outdir = None;
            let mut positional = None;
            let mut workers = DOWNLOAD_CONCURRENCY;
            let mut it = rest.iter();
            while let Some(arg) = it.next() {
                match arg.as_str() {
                    "--all" => all = true,
                    "--dist" => {
                        let v = it.next().ok_or_else(|| AppError::msg("Missing value for --dist"))?;
                        outdir = Some(expand_tilde(v));
                    }
                    "--url" => {
                        let v = it.next().ok_or_else(|| AppError::msg("Missing value for --url"))?;
                        url = Some(v.clone());
                    }
                    "--workers" => {
                        let v = it.next().ok_or_else(|| AppError::msg("Missing value for --workers"))?;
                        workers = v
                            .parse::<usize>()
                            .map_err(|_| AppError::msg("Invalid --workers value"))?;
                    }
                    "--refresh" => {}
                    a if !a.starts_with('-') => {
                        if positional.is_none() {
                            positional = Some(expand_tilde(a));
                        }
                    }
                    other => return Err(AppError::msg(format!("Unknown option: {other}"))),
                }
            }
            let final_dir = outdir
                .or(positional)
                .or_else(|| env::var_os("LMS_OUTDIR").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("lms_files"));
            if !all && url.is_none() {
                return Err(AppError::msg(
                    "Usage: nvu-scraper download [--all | --url <url>] [--dist <dir>] [dir]",
                ));
            }
            Command::Download {
                all,
                url,
                outdir: final_dir,
                workers,
            }
        }
        other => return Err(AppError::msg(format!("Unknown command: {other}"))),
    };

    Ok((cmd, refresh))
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let (cmd, refresh) = match parse_args(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            print_usage();
            return Err(e);
        }
    };

    match cmd {
        Command::Help => {
            print_usage();
            return Ok(());
        }
        Command::Login => {
            let (id, key) = resolve_credentials(true)?;
            eprintln!("Logging in...");
            Lms::login_with_credentials(&id, &key)?;
            eprintln!("Logged in successfully.");
            return Ok(());
        }
        Command::Logout => {
            let cf = cookie_file();
            if cf.exists() {
                fs::remove_file(&cf)?;
            }
            eprintln!("Logged out.");
            return Ok(());
        }
        Command::Mcp => {
            return mcp::serve();
        }
        Command::CacheClear => {
            let cd = cache_dir();
            if cd.exists() {
                fs::remove_dir_all(&cd)?;
            }
            let df = lms_data_file();
            if df.exists() {
                fs::remove_file(&df)?;
            }
            eprintln!("Cache cleared");
            return Ok(());
        }
        _ => {}
    }

    let lms = Lms::connect()?;
    eprintln!("OK");

    match cmd {
        Command::LmsData => {
            let (materials, schedule, grades, questions) = thread::scope(|s| -> Result<_> {
                let m = s.spawn(|| lms.get_materials(refresh));
                let sc = s.spawn(|| lms.get_schedule(refresh));
                let g = s.spawn(|| lms.get_grades(refresh));
                let q = s.spawn(|| lms.get_question_bank(refresh));
                Ok((
                    m.join().map_err(|_| AppError::msg("Materials worker panicked"))??,
                    sc.join().map_err(|_| AppError::msg("Schedule worker panicked"))??,
                    g.join().map_err(|_| AppError::msg("Grades worker panicked"))??,
                    q.join().map_err(|_| AppError::msg("Questions worker panicked"))??,
                ))
            })?;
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
        }
        Command::Materials => {
            println!("{}", serde_json::to_string_pretty(&lms.get_materials(refresh)?)?);
        }
        Command::Schedule => {
            println!("{}", serde_json::to_string_pretty(&lms.get_schedule(refresh)?)?);
        }
        Command::Grades => {
            println!("{}", serde_json::to_string_pretty(&lms.get_grades(refresh)?)?);
        }
        Command::Questions => {
            println!("{}", serde_json::to_string_pretty(&lms.get_question_bank(refresh)?)?);
        }
        Command::Profile => {
            println!("{}", serde_json::to_string_pretty(&lms.get_profile(refresh)?)?);
        }
        Command::Gpa => {
            println!("{}", serde_json::to_string_pretty(&lms.get_gpa(refresh)?)?);
        }
        Command::Absence => {
            println!("{}", serde_json::to_string_pretty(&lms.get_absence(refresh)?)?);
        }
        Command::Warnings => {
            println!("{}", serde_json::to_string_pretty(&lms.get_warnings(refresh)?)?);
        }
        Command::Quizzes => {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &lms.get_cached::<Vec<QuizOrExam>>("quizzes", "/Quizzes/GetStudentQuizzes", refresh)?
                )?
            );
        }
        Command::Exams => {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &lms.get_cached::<Vec<QuizOrExam>>("exams", "/ExamQuiz/GetStudentExams", refresh)?
                )?
            );
        }
        Command::Announcements => {
            println!("{}", serde_json::to_string_pretty(&lms.get_announcements(refresh)?)?);
        }
        Command::Endpoint(spec) => {
            println!("{}", serde_json::to_string_pretty(&lms.fetch_spec(spec, refresh)?)?);
        }
        Command::Answers { sub } => {
            let mut data = lms.get_question_bank(refresh)?;
            if let Some(filter) = sub {
                let needle = filter.to_lowercase();
                data.retain(|k, _| k.to_lowercase().contains(&needle));
            }
            if data.is_empty() {
                println!("{{}}");
                return Ok(());
            }

            lms.fetch_answers(&mut data);

            let df = lms_data_file();
            let mut existing: LmsData = fs::read(&df)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            for (k, v) in &data {
                existing.questions.insert(k.clone(), v.clone());
            }
            atomic_write_json(&df, &existing, None)?;

            println!("{}", serde_json::to_string_pretty(&data)?);
        }
        Command::Download {
            all,
            url,
            outdir,
            workers,
        } => {
            if all {
                let data = lms.get_materials(refresh)?;
                lms.download_materials(&data, &outdir, workers);
            } else if let Some(u) = url {
                lms.download_url(&u, &outdir)?;
            }
        }
        Command::Help | Command::Login | Command::Logout | Command::Mcp | Command::CacheClear => unreachable!(),
    }

    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aspnet_hidden_inputs() {
        let html = r#"
            <form>
              <input type="hidden" name="__VIEWSTATE" id="__VIEWSTATE" value="abc+123&amp;==" />
              <input value='tok&#39;en' name='__EVENTVALIDATION' type='hidden'/>
              <input type="text" name="txtname" value="ignored" />
            </form>
        "#;
        let hidden = parse_hidden_inputs(html);
        assert_eq!(hidden.get("__VIEWSTATE").map(String::as_str), Some("abc+123&=="));
        assert_eq!(hidden.get("__EVENTVALIDATION").map(String::as_str), Some("tok'en"));
        assert!(!hidden.contains_key("txtname"));
    }

    #[test]
    fn sanitizes_names_and_buckets() {
        assert_eq!(safe_name("../evil:name?.pdf"), "_evil_name_.pdf");
        assert_eq!(safe_name("..."), "file");
        assert_eq!(percent_decode("Lecture%201%20%26%202.pdf"), "Lecture 1 & 2.pdf");

        let mk = |name: &str| Material {
            file_id: serde_json::json!(1),
            file_name: name.into(),
            file_type: "pdf".into(),
            size: "10".into(),
            download_url: String::new(),
            week: serde_json::json!(1),
            is_file: true,
            external_url: None,
        };
        assert_eq!(file_bucket(&mk("Lab 3")), "labs");
        assert_eq!(file_bucket(&mk("labs-intro")), "labs");
        assert_eq!(file_bucket(&mk("Collaboration")), "lectures");
        assert_eq!(target_name(&mk("Week 1")), "Week 1.pdf");
    }

    #[test]
    fn rejects_unknown_command() {
        assert!(parse_args(&["gradse".to_string()]).is_err());
    }

    #[test]
    fn cookie_jar_roundtrip() {
        let mut jar = CookieJar::default();
        let mut headers = HeaderMap::new();
        if let Ok(v) = "ASP.NET_SessionId=xyz123; Path=/; HttpOnly".parse() {
            headers.append("set-cookie", v);
        }
        if let Ok(v) = "Auth=abc=def; SameSite=Lax".parse() {
            headers.append("set-cookie", v);
        }
        jar.ingest(&headers);
        assert_eq!(
            jar.map.get("ASP.NET_SessionId").map(String::as_str),
            Some("xyz123")
        );
        assert_eq!(jar.map.get("Auth").map(String::as_str), Some("abc=def"));
    }
}
