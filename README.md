# NileValleyUniversity-API

Fast, dependency-light Rust CLI & scraper for the Nile Valley University LMS (`https://lms.nv.edu.eg`).

## Features

- **Single pooled HTTP client (`ureq` + `rustls`)** — no dual-client cookie copying.
- **Typed `serde` schemas** for upstream API payloads and normalized output JSON (`BTreeMap` for deterministic key ordering).
- **Atomic writes** for caches, `lms_data.json`, and session cookies (prevents torn reads by external consumers like Quickshell).
- **Restrictive cookie permissions (`0600`)** on `~/.lms_cookies.json`.
- **Streaming downloads** straight to `.part` files with automatic cleanup on failure and atomic rename on completion.
- **Bounded OS-thread concurrency** via `std::thread::scope` (no heavy async runtime).
- **Strict CLI parsing** (exits non-zero on unknown commands/flags instead of silently falling through).

## Build & Run

```bash
cargo build --release
cargo test
```

### Environment Variables

| Variable | Description | Default |
|---|---|---|
| `LMS_ID` | Student ID (required for fresh login) | — |
| `LMS_KEY` | Password (required for fresh login) | — |
| `LMS_DATA_FILE` | Output path for combined `lms-data` and `answers` merges | `~/.local/state/noon/lms_data.json` |
| `LMS_REFRESH` | Set to `1` to bypass cache | `0` |
| `LMS_OUTDIR` | Default output directory for `download` | `lms_files` |

### Commands

```text
nvu-scraper lms-data [--refresh]                  Fetch all data concurrently -> lms_data.json
nvu-scraper materials [--refresh]                 Print materials JSON
nvu-scraper schedule [--refresh]                  Print schedule JSON
nvu-scraper grades [--refresh]                    Print grades JSON
nvu-scraper questions [--refresh]                 Print question bank JSON (no answers)
nvu-scraper answers [--sub NAME] [--refresh]      Fetch question answers & merge into lms_data.json
nvu-scraper download --all [--dist DIR] [--workers N]
nvu-scraper download --url URL [--dist DIR]
nvu-scraper cache clear                           Remove ~/.lms_cache and LMS_DATA_FILE
```

## Implemented Endpoints

Base URL: `https://lms.nv.edu.eg`

| Method | Path | Auth | Request | Purpose |
|---|---|---|---|---|
| `GET` | `/login.aspx` | Public | — | Fetch ASP.NET hidden form fields (`__VIEWSTATE`, `__EVENTVALIDATION`, etc.) |
| `POST` | `/login.aspx` | Public | Form: `txtname`, `txtPass`, `Button1=Login`, `type=1`, + hidden inputs | Authenticate and receive session cookies (manual redirect handling to capture `Set-Cookie` on every hop) |
| `GET` | `/ELearning/GetStudentElearningCourses` | Cookie | — | List course materials (files & external links) |
| `GET` | `/ELearning/DowloadFile?FileId={id}` | Cookie | Query: `FileId` | Download a material file *(upstream typo `DowloadFile` preserved)* |
| `POST` | `/StudentSchedual/Report_StudentTable` | Cookie | Empty body | Fetch student timetable entries *(upstream typo `StudentSchedual` preserved)* |
| `POST` | `/StudentSchedual/GetAllIntervals` | Cookie | Empty body | Fetch period/interval time ranges mapped by `IntervalId` |
| `POST` | `/GradeBook/StudentAssignmentsAndQuizes` | Cookie | Empty body | Fetch assignments and quizzes grades per course |
| `POST` | `/Questions/GetStudentCourses4` | Cookie | Empty body | List courses with question banks (also used as session health check) |
| `POST` | `/Questions/GetStduentQuestions` | Cookie | JSON: `{"CourseId": id}` | Fetch questions for a course *(upstream typo `GetStduentQuestions` preserved)* |
| `GET` | `/Questions/GetSharedQuestionData?QuestionId={id}` | Cookie | Query: `QuestionId` | Fetch answer options and `DefaultMark` for a question |

## Discovered Endpoints (Not Yet Implemented)

| Method | Path | Source | Notes |
|---|---|---|---|
| `GET`/`POST` | `/PasswordRecovery/Verification` | Public `/login.aspx` HTML | Password recovery flow |

> **Discovery status:** The local session cookie (`~/.lms_cookies.json`) was expired during discovery (`POST /Questions/GetStudentCourses4` returned `[]`), so only the public login page (`/login.aspx` and `/assets/login/login.js`) could be inspected. No unauthenticated guessing/probing of internal routes was performed. Once logged in with a valid `LMS_ID`/`LMS_KEY`, inspect the authenticated dashboard HTML and its referenced JS bundles to enumerate all remaining portal endpoints.

## TODO

### Endpoint Discovery (Requires Active Authenticated Session)
- [ ] Log in with `LMS_ID`/`LMS_KEY` and crawl authenticated navigation menus & JS bundles for exact endpoint paths and payloads:
  - [ ] Student profile & academic info
  - [ ] Attendance records
  - [ ] Announcements & notifications
  - [ ] Upcoming exams / online quizzes & attempt submission status
  - [ ] Assignments list, deadlines, and submission status
  - [ ] Course registration / enrolled courses metadata
  - [ ] Tuition / fees / financial statements
  - [ ] Internal messages / mail
  - [ ] Academic calendar / holidays
  - [ ] Transcript / final semester grades (GPA)
- [ ] Document `/PasswordRecovery/Verification` request/response format

### Implementation Roadmap
- [ ] Implement newly discovered read-only endpoints behind typed `serde` structs
- [ ] Add automatic single re-login retry when an endpoint or download returns `SessionError` mid-run
- [ ] Replace `serde_json::Value` with concrete types (`i64`/`String`) on fields whose upstream types are confirmed stable
- [ ] Extract `src/lib.rs` so external Rust apps can consume `Lms` directly without shelling out to the CLI
- [ ] Add structured error reporting for partial failures in `fetch_answers` (e.g. HTTP status breakdown / optional `--verbose`)
- [ ] Add integration tests using a local mock HTTP server covering login redirects, `SessionError` detection, and atomic cache writes
- [ ] Wire `LMSService.qml` (in the NVU Quickshell plugin) to invoke the compiled `nvu-scraper` binary instead of `scraper.py`

## License

See [LICENSE](LICENSE).
