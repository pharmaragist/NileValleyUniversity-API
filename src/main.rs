mod lms;
mod mcp;

use lms::{
    atomic_write_json, clear_cache, cookie_file, expand_tilde, find_endpoint, lms_data_file,
    AppError, EndpointSpec, Lms, LmsData, Result, DOWNLOAD_CONCURRENCY, ENDPOINTS,
};
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::Command as ProcCommand;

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

fn resolve_credentials(force_prompt: bool) -> Result<(String, String)> {
    if !force_prompt {
        let id = env::var("LMS_ID").unwrap_or_default();
        let key = env::var("LMS_KEY").unwrap_or_default();
        if !id.is_empty() && !key.is_empty() {
            return Ok((id, key));
        }
    }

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

fn connect_interactive() -> Result<Lms> {
    if let Some(existing) = Lms::from_saved_session() {
        return Ok(existing);
    }
    let (id, key) = resolve_credentials(false)?;
    eprintln!("Logging in...");
    Lms::connect(&id, &key)
}

enum Command {
    Help,
    Login,
    Logout,
    Mcp,
    McpHttp { addr: String },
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
    eprintln!("  mcp             Run stdio MCP server (42 tools, 10 resources, 3 prompts)");
    eprintln!("  mcp-http [addr] Run stateless Streamable HTTP MCP server (default: 127.0.0.1:8080)");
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
        "mcp-http" => Command::McpHttp {
            addr: rest
                .first()
                .cloned()
                .or_else(|| env::var("MCP_ADDR").ok().filter(|s| !s.is_empty()))
                .unwrap_or_else(|| "127.0.0.1:8080".to_string()),
        },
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
                    "--sub" => {
                        sub = Some(
                            it.next()
                                .ok_or_else(|| AppError::msg("Missing value for --sub"))?
                                .clone(),
                        );
                    }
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
                        let v = it
                            .next()
                            .ok_or_else(|| AppError::msg("Missing value for --dist"))?;
                        outdir = Some(expand_tilde(v));
                    }
                    "--url" => {
                        let v = it
                            .next()
                            .ok_or_else(|| AppError::msg("Missing value for --url"))?;
                        url = Some(v.clone());
                    }
                    "--workers" => {
                        let v = it
                            .next()
                            .ok_or_else(|| AppError::msg("Missing value for --workers"))?;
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
        Command::McpHttp { addr } => {
            return mcp::serve_http(&addr);
        }
        Command::CacheClear => {
            clear_cache()?;
            eprintln!("Cache cleared");
            return Ok(());
        }
        _ => {}
    }

    let lms = connect_interactive()?;
    eprintln!("OK");

    match cmd {
        Command::LmsData => {
            lms.refresh_all(refresh)?;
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
            println!("{}", serde_json::to_string_pretty(&lms.get_quizzes(refresh)?)?);
        }
        Command::Exams => {
            println!("{}", serde_json::to_string_pretty(&lms.get_exams(refresh)?)?);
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
        Command::Help
        | Command::Login
        | Command::Logout
        | Command::Mcp
        | Command::McpHttp { .. }
        | Command::CacheClear => {
            unreachable!()
        }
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
    fn rejects_unknown_command() {
        assert!(parse_args(&["gradse".to_string()]).is_err());
    }
}
