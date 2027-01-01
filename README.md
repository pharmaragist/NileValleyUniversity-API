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
nvu-scraper login                                 Sign in interactively (asks for Student ID & password, hidden echo)
nvu-scraper logout                                Remove saved session cookies
nvu-scraper mcp                                   Run stdio MCP server (42 tools, 10 resources, 3 prompts)
nvu-scraper lms-data [--refresh]                  Fetch core + academic snapshot concurrently -> lms_data.json
nvu-scraper materials [--refresh]                 Print materials JSON
nvu-scraper schedule [--refresh]                  Print schedule JSON
nvu-scraper grades [--refresh]                    Print grades JSON
nvu-scraper questions [--refresh]                 Print question bank JSON (no answers)
nvu-scraper answers [--sub NAME] [--refresh]      Fetch question answers & merge into lms_data.json
nvu-scraper profile [--refresh]                   Print student academic profile JSON
nvu-scraper gpa [--refresh]                       Print semester/cumulative GPA progress JSON
nvu-scraper absence [--refresh]                   Print lecture absence records JSON
nvu-scraper warnings [--refresh]                  Print absence warnings JSON
nvu-scraper assignments [--refresh]               Print student assignments JSON
nvu-scraper quizzes [--refresh]                   Print student quizzes JSON
nvu-scraper exams [--refresh]                     Print student exams JSON
nvu-scraper announcements [--refresh]             Print announcements & unread counts JSON
nvu-scraper results [--refresh]                   Print final results JSON
nvu-scraper exam-schedule [--refresh]             Print exam schedule JSON
nvu-scraper download --all [--dist DIR] [--workers N]
nvu-scraper download --url URL [--dist DIR]
nvu-scraper cache clear                           Remove ~/.lms_cache and LMS_DATA_FILE
```

## MCP Server

Run `nvu-scraper mcp` to start the zero-dependency stdio MCP server (JSON-RPC 2.0) with full `tools`, `resources`, and `prompts` support:

- **42 tools**: 6 power tools (`lms_status`, `lms_overview`, `lms_search`, `lms_refresh_all`, `lms_cache_clear`, `lms_download`), 12 core dataset tools, and all 24 `ENDPOINTS` tools.
- **10 resources**: `nvu://overview`, `nvu://profile`, `nvu://gpa`, `nvu://schedule`, `nvu://materials`, `nvu://grades`, `nvu://questions`, `nvu://absence`, `nvu://warnings`, `nvu://announcements`.
- **3 prompts**: `study_plan`, `exam_prep` (takes `subject`), `attendance_check`.

```json
{
  "mcpServers": {
    "nvu-lms": {
      "command": "/path/to/nvu-scraper",
      "args": ["mcp"]
    }
  }
}
```

Authenticate once with `nvu-scraper login` (or pass `LMS_ID`/`LMS_KEY` via `env`).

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
| `GET` | `/Profile/GetStudentAcademicData` | Cookie | — | Student academic profile, level, hours, GPA, advisor, warning count |
| `GET` | `/GPAProgress/RepoChart_SGPAProgress` | Cookie | — | Semester/cumulative GPA progress history |
| `GET` | `/SemesterWorks/Report_StudentAllAbs` | Cookie | — | Per-lecture attendance & absence records |
| `GET` | `/SemesterWorks/Report_StudentWarnings` | Cookie | — | Per-course absence warnings |
| `GET` | `/Assignment/GetStudentAssignments` | Cookie | — | Student assignments grouped by course |
| `GET` | `/Quizzes/GetStudentQuizzes` | Cookie | — | Student quizzes with dates, attempts, grades, status |
| `GET` | `/ExamQuiz/GetStudentExams` | Cookie | — | Student exams with dates, attempts, grades, status |
| `GET` | `/Announcement/GetAnnouncement` | Cookie | — | Announcements list + notification/announcement/message unread counts |
| `GET` | `/FinalResult/StudentResult` | Cookie | — | Final semester results |
| `GET` | `/StudentExamSchedual/RepoData_StudentExamSchedule` | Cookie | — | Exam schedule *(upstream typo `StudentExamSchedual` preserved)* |

## Full Endpoint Catalog & TODO

Discovered by crawling 44 authenticated portal pages, depth-2 sub-pages, `/signalr/hubs`, JS bundles, and public `/login.aspx` — **200+ unique endpoints & 3 SignalR hubs**.
Legend: `[x]` implemented, `[ ]` not yet implemented. Methods marked `?` were referenced without an explicit `type:`/`$.get`/`$.post` wrapper in inline JS.

### Real-Time SignalR Hubs (`/signalr/hubs`)
- [ ] `hub:announcementHub`
- [ ] `hub:getOnlineHub`
- [ ] `hub:notificationHUB`

### Auth & User Profile
- [x] `GET` `/login.aspx`
- [x] `POST` `/login.aspx`
- [ ] `?` `/Login/Lock`
- [ ] `?` `/Login/UnLockScreen`
- [ ] `?` `/Login/SignOut`
- [ ] `?` `/PasswordRecovery/Verification` *(public `/login.aspx`)*
- [ ] `?` `/PasswordRecovery/SubmitMobileNumber`
- [ ] `?` `/PasswordRecovery/VerifiyCode` *(upstream typo preserved)*
- [ ] `?` `/PasswordRecovery/RecoverPassword`
- [ ] `?` `/UserProfile/AccountSettings`
- [ ] `POST` `/UserProfile/ChanagePassword` *(upstream typo preserved)*
- [ ] `POST` `/UserProfile/UpdateUserTheme`
- [ ] `?` `/Profile/CheckIfUpdateAllowed`
- [ ] `?` `/Profile/DowloadFile`
- [x] `GET` `/Profile/GetStudentAcademicData`
- [x] `GET` `/Profile/GetStudentData_StudentsAffairs`
- [ ] `?` `/Profile/Gettime`
- [ ] `POST` `/Profile/SetAnnouncmentsSeen`
- [ ] `?` `/Profile/StartMergePhoto`
- [ ] `?` `/Profile/StartuploadPhoto`
- [x] `GET` `/Profile/StudentFiles`
- [ ] `POST` `/Profile/UpdateAnnounceStatus`
- [ ] `?` `/Profile/UpdateStudentData_StudentsAffairs`
- [ ] `POST` `/Profile/UpdateStudentPhoto_StudentsAffairs`

### E-Learning & Question Bank
- [x] `GET` `/ELearning/GetStudentElearningCourses`
- [x] `GET` `/ELearning/DowloadFile`
- [x] `POST` `/Questions/GetStudentCourses4`
- [x] `POST` `/Questions/GetStduentQuestions`
- [x] `GET` `/Questions/GetSharedQuestionData`
- [ ] `POST` `/Questions/GetEssayQuestionDataSharedStudent`
- [ ] `?` `/Questions/GetMatchingQuestionDataShared`
- [ ] `?` `/Questions/GetQuestionsTypes`
- [ ] `POST` `/Questions/GetShortQuestionDataShared`
- [ ] `?` `/Questions/QuestionContainer`
- [ ] `?` `/CoursesSpecs/DownLoadCoursefFile`
- [ ] `?` `/CoursesSpecs/DownLoadCvFile`
- [x] `GET` `/CoursesSpecs/GetStudentQuality`

### Schedule, Exams & Attendance
- [x] `POST` `/StudentSchedual/Report_StudentTable`
- [x] `POST` `/StudentSchedual/GetAllIntervals`
- [ ] `?` `/StudentSchedual/GetAllHoursDistribution`
- [ ] `?` `/StudentSchedual/ReportExport_StudentSchedule`
- [x] `GET` `/StudentExamSchedual/RepoData_StudentExamSchedule`
- [x] `GET` `/SemesterWorks/Report_StudentAllAbs`
- [x] `GET` `/SemesterWorks/Report_StudentWarnings`
- [ ] `?` `/QRCode/ScanCode`

### Grades, Results & GPA
- [x] `POST` `/GradeBook/StudentAssignmentsAndQuizes`
- [ ] `POST` `/GradeBook/ReportExport_StudentGrades`
- [x] `GET` `/FinalResult/StudentResult`
- [x] `GET` `/GPAProgress/RepoChart_SGPAProgress`

### Assignments, Quizzes, Exams & Discussions
- [x] `GET` `/Assignment/GetStudentAssignments`
- [ ] `?` `/Assignment/GetStudentWithGroup`
- [ ] `?` `/StudentAnswer/AssignmentPage`
- [x] `GET` `/Quizzes/GetStudentQuizzes`
- [ ] `?` `/Quizzes/QuizAttempts`
- [ ] `?` `/Quizzes/QuizStart`
- [ ] `?` `/Quizzes/GetStudentAttempts`
- [ ] `?` `/Quizzes/StartStudentAttempt`
- [ ] `?` `/Quizzes/SubmitStudentAttempt`
- [ ] `?` `/Quizzes/AttemptAnswers`
- [ ] `?` `/Quizzes/CheckRoomSecurity`
- [x] `GET` `/ExamQuiz/GetStudentExams`
- [x] `GET` `/PlacementStudent/GetStudentPlacements`
- [ ] `?` `/PlacementStudent/PlacementAttempts`
- [ ] `?` `/PlacementStudent/GetStudentAttempts`
- [ ] `?` `/PlacementStudent/StartAttempt`
- [ ] `?` `/PlacementStudent/StartStudentAttempt`
- [ ] `?` `/PlacementStudent/AttemptAnswers`
- [x] `GET` `/Discussion/GetCourseOfUser`
- [ ] `?` `/Sessions/SessionPage`

### Course Registration & History
- [ ] `GET` `/Registered/AddProposalCourse`
- [ ] `GET` `/Registered/CancelCourseRegisteration`
- [ ] `?` `/Registered/GetAllHoursDistribution`
- [ ] `?` `/Registered/GetAllIntervals`
- [ ] `GET` `/Registered/GetCoursePrerequisites`
- [ ] `GET` `/Registered/GetCourseSchedual`
- [ ] `GET` `/Registered/GetOthersPrerequisites`
- [ ] `?` `/Registered/GetProposalAvailableCourses`
- [ ] `?` `/Registered/GetProposalCourses`
- [ ] `GET` `/Registered/GetStudentCourseGradesHistory`
- [ ] `GET` `/Registered/GetStudentFinancialInfo`
- [ ] `?` `/Registered/GetStudentProgramGroups`
- [ ] `?` `/Registered/GetStudentProposalInfo`
- [ ] `GET` `/Registered/GetStudentResiterationCourses`
- [ ] `?` `/Registered/GetStudentResiterationInfo`
- [ ] `?` `/Registered/GetStudentTable`
- [ ] `GET` `/Registered/RegisterStudentCourse`
- [ ] `GET` `/Registered/RemoveProposalCourse`
- [ ] `?` `/Registered/ReportExport_AcademicWarning`
- [ ] `?` `/Registered/ReportExport_RegisterationProposal`
- [ ] `?` `/Registered/Report_StudentRegisteredSubjects`
- [ ] `?` `/Registered/StartMergeWarning`
- [ ] `?` `/Registered/StartUploadWarning`
- [ ] `?` `/CourseHistory/GetProgramsubjects_forReg`
- [x] `GET` `/CourseHistory/Report_StudentRegistrationHistory`
- [x] `GET` `/Desires/GetStudentDesires`
- [ ] `POST` `/Desires/UpdateProgramDesires`

### Announcements, Events Calendar & Notifications
- [ ] `?` `/Announcement/AddEvent`
- [ ] `?` `/Announcement/AddToDoList`
- [ ] `POST` `/Announcement/DeleteEvent`
- [ ] `POST` `/Announcement/GetAllEvents`
- [x] `GET` `/Announcement/GetAnnouncement`
- [x] `GET` `/Announcement/GetEventsTypes`
- [x] `GET` `/Announcement/GetTodayEvents`
- [ ] `POST` `/Announcement/UpdateAnnounceStatus`
- [ ] `POST` `/Announcement/UpdateEventDate`
- [ ] `POST` `/Announcement/UpdateSkipStatus`
- [ ] `POST` `/Home/UpdateAnnounceStatus`
- [ ] `POST` `/announcements/Setannouncementseen`
- [ ] `?` `/Notifications/GetNotifications`
- [ ] `?` `/Notifications/GetStudentLatestNotifications`
- [ ] `POST` `/Notifications/SetNotificationSeen`

### Messages & Meetings
- [ ] `POST` `/Messages/AddMessages`
- [ ] `POST` `/Messages/DoSeenBetweenTwoUserMessage`
- [ ] `?` `/Messages/Download`
- [ ] `POST` `/Messages/GetChatBetweenTwoUsers`
- [ ] `?` `/Messages/GetStudentLatestMessages`
- [x] `POST` `/Messages/GetStudentOnlineMess`
- [ ] `?` `/Messages/StartMerge`
- [ ] `?` `/Messages/StartUpload`
- [ ] `?` `/QriibStudentMeeting/GetMeetingObj`
- [ ] `?` `/QriibStudentMeeting/GetMeetingOpenedNow`
- [x] `GET` `/QriibStudentMeeting/GetStudentMeeting`
- [ ] `POST` `/QriibStudentMeeting/JoinMeeting`
- [ ] `?` `/QriibStudentMeeting/JoinMeetingVlc`
- [ ] `?` `/QriibStudentMeeting/LeaveMeetingVlc`
- [ ] `?` `/QriibStudentMeeting/Meeting`
- [ ] `GET` `/StudentMeeting/LeaveMeetingVlc`
- [ ] `?` `/StudentMeeting/createMember`

### Financial & Balance Requests
- [ ] `?` `/Financial/Dowload`
- [ ] `?` `/Financial/RepoData_GetStudentHoursRequests`
- [ ] `?` `/Financial/Report_StudentStatmentNew`
- [x] `GET` `/Financial/StudentStatmentNew`
- [x] `GET` `/StudentBalanceRequest/BankTypes`
- [ ] `?` `/StudentBalanceRequest/CheckValidation`
- [ ] `?` `/StudentBalanceRequest/CheckValidationFawry`
- [ ] `?` `/StudentBalanceRequest/Download`
- [ ] `POST` `/StudentBalanceRequest/GetDays`
- [ ] `?` `/StudentBalanceRequest/StartMerge`
- [ ] `?` `/StudentBalanceRequest/StartMergeFawry`
- [ ] `?` `/StudentBalanceRequest/StartUpload`
- [ ] `?` `/StudentBalanceRequest/StartUploadFawry`
- [ ] `?` `/StudentFinancial/AddPaymentGraduationPermission`
- [ ] `?` `/StudentFinancial/AddPaymentPermission`
- [ ] `POST` `/StudentFinancial/DeleteGraduationPermission`
- [ ] `POST` `/StudentFinancial/DeletePermission`
- [ ] `?` `/StudentFinancial/GetBusLocationCost`
- [ ] `?` `/StudentFinancial/GetDataBySemesterId`
- [ ] `?` `/StudentFinancial/GetNutritionCost`
- [ ] `?` `/StudentFinancial/GetRoomCost`
- [ ] `POST` `/StudentFinancial/GraduationPermissionPaymentObj`
- [ ] `POST` `/StudentFinancial/LoadStudentGraduation`
- [ ] `?` `/StudentFinancial/PermissionPaymentObj`
- [ ] `?` `/StudentFinancial/StudentGraduationArchieve`
- [x] `GET` `/StudentFinancial/StudentPermissionsArchieve`
- [ ] `?` `/StudentFinancial/UpdatePaymentGraduationPermission`
- [ ] `?` `/StudentFinancial/UpdatePaymentPermission`

### Documents, Events, Military, Questionnaires, Support & Videos
- [ ] `?` `/Documents/EnrollmentCertificate`
- [x] `GET` `/Documents/DocumentRequestList`
- [x] `GET` `/Documents/DocumentServicesList`
- [ ] `?` `/Documents/RequestDetails`
- [ ] `?` `/Documents/RequestDocument`
- [ ] `?` `/Documents/RequestDocumentUpdate`
- [ ] `?` `/StudentEvents/AddGroupStudentEvent`
- [ ] `?` `/StudentEvents/AddStudentEvent`
- [ ] `?` `/StudentEvents/EventStudentsArchieve`
- [ ] `?` `/StudentEvents/EventStudentsPlaysArchieve`
- [ ] `?` `/MilitaryServices/ChangeSize`
- [ ] `?` `/MilitaryServices/DeleteStudentBySelf`
- [ ] `POST` `/MilitaryServices/GetUniformSize`
- [ ] `?` `/MilitaryServices/RegisterStudentBySelf`
- [x] `GET` `/MilitaryServices/StudentMilitaryServiceList`
- [ ] `POST` `/Questionnaire/CheckIfQuestionnaireIsFinish`
- [ ] `POST` `/Questionnaire/GetCourseQustions`
- [x] `GET` `/Questionnaire/GetQuestionnaireSubjects`
- [ ] `?` `/Questionnaire/Questionnaire`
- [ ] `POST` `/Questionnaire/SubmitQuestionnaireAnswers`
- [x] `GET` `/StudentQuestionnaire/StudentQuestionnaireList`
- [ ] `?` `/StudentQuestionnaire/StudentQuestionnaireQuestions`
- [ ] `POST` `/StudentQuestionnaire/SubmitQuestionnaireAnswers`
- [ ] `?` `/Support/AddSupportTicket`
- [ ] `?` `/Support/Addcomment`
- [ ] `?` `/Support/DeletSupportTicket`
- [ ] `?` `/Support/Deletecomment`
- [x] `GET` `/Support/GetSupportTickets`
- [ ] `?` `/Support/Replycomment`
- [ ] `?` `/Support/StartMerge`
- [ ] `?` `/Support/StartUpload`
- [ ] `?` `/Support/Updatecomment`
- [ ] `?` `/SystemReports/Dowload`
- [ ] `POST` `/Videos/AddVideoComment`
- [ ] `POST` `/Videos/AddVideoCommentReply`
- [ ] `POST` `/Videos/DeleteVideoComment`
- [x] `GET` `/Videos/GetStaffVideos`
- [ ] `POST` `/Videos/GetVideoData`
- [ ] `POST` `/Videos/GetVideoLikes`
- [ ] `POST` `/Videos/UnlikeVideo`
- [ ] `POST` `/Videos/UpdateVideoComment`
- [ ] `?` `/Videos/Videos`
- [ ] `POST` `/Videos/WatchVideo`
- [ ] `POST` `/Videos/likeVideo`

## Rust API Roadmap
- [x] Implement high-value read-only endpoints first (`StudentResult`, `RepoChart_SGPAProgress`, `Report_StudentAllAbs`, `Report_StudentWarnings`, `RepoData_StudentExamSchedule`, `GetStudentAssignments`, `GetStudentQuizzes`, `GetStudentExams`, `GetAnnouncement`, `GetStudentAcademicData`)
- [ ] Add essay/short/matching question answer fetchers (`GetEssayQuestionDataSharedStudent`, `GetShortQuestionDataShared`, `GetMatchingQuestionDataShared`)
- [ ] Add automatic single re-login retry when an endpoint or download returns `SessionError` mid-run
- [ ] Replace `serde_json::Value` with concrete types (`i64`/`String`) on fields whose upstream types are confirmed stable
- [ ] Extract `src/lib.rs` so external Rust apps can consume `Lms` directly without shelling out to the CLI
- [ ] Add integration tests using a local mock HTTP server covering login redirects, `SessionError` detection, and atomic cache writes
- [x] Wire `LMSService.qml` (in the NVU Quickshell plugin) to invoke the compiled `nvu-scraper` binary instead of `scraper.py`

## License

See [LICENSE](LICENSE).
