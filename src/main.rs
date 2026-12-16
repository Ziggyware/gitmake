use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

// Single-pass directory scan bitmask flags
const SCAN_HAS_FILES: u8 = 1 << 0;
const SCAN_HAS_CARGO: u8 = 1 << 1;
const SCAN_HAS_NODE: u8 = 1 << 2;
const SCAN_HAS_DENO: u8 = 1 << 3;
const SCAN_HAS_DOTNET_CPP: u8 = 1 << 4;
const SCAN_HAS_PYTHON: u8 = 1 << 5;

const REQUIRED_IGNORES: &[&str] = &["node_modules/", "obj/", "bin/", "target/", ".env"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visibility {
    Public,
    Private,
}

struct Config {
    repo_name: Option<String>,
    visibility: Visibility,
    description: Option<String>,
    message: String,
    owner: String,
    no_gitignore: bool,
    dry_run: bool,
    help: bool,
}

enum SpawnOutcome<T> {
    Ok(T),
    NotFound,
    Failed(String),
}

enum RemoteState {
    Missing,
    Reachable,
    Unreachable,
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config {
        repo_name: None,
        visibility: Visibility::Public,
        description: None,
        message: String::from("Initial commit"),
        owner: String::from("ziggyware"),
        no_gitignore: false,
        dry_run: false,
        help: false,
    };

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        let norm = arg.trim_start_matches(['-', '/']).to_ascii_lowercase();
        match norm.as_str() {
            "h" | "?" | "help" => cfg.help = true,
            "private" | "priv" | "p" => cfg.visibility = Visibility::Private,
            "public" | "pub" => cfg.visibility = Visibility::Public,
            "no-gitignore" | "nogitignore" => cfg.no_gitignore = true,
            "dry-run" | "dryrun" | "n" => cfg.dry_run = true,
            "desc" | "description" | "d" => {
                cfg.description = Some(
                    args.next()
                        .ok_or_else(|| format!("missing value for {arg}"))?,
                );
            }
            "m" | "msg" | "message" => {
                cfg.message = args
                    .next()
                    .ok_or_else(|| format!("missing value for {arg}"))?;
            }
            "owner" | "o" => {
                cfg.owner = args
                    .next()
                    .ok_or_else(|| format!("missing value for {arg}"))?;
            }
            _ => {
                if let Some(rest) = norm.strip_prefix("desc=").or_else(|| norm.strip_prefix("desc:")) {
                    cfg.description = Some(rest.to_string());
                } else if let Some(rest) = norm.strip_prefix("msg=").or_else(|| norm.strip_prefix("msg:")) {
                    cfg.message = rest.to_string();
                } else if let Some(rest) = norm.strip_prefix("owner=").or_else(|| norm.strip_prefix("owner:")) {
                    cfg.owner = rest.to_string();
                } else if arg.starts_with(['-', '/']) {
                    return Err(format!("unknown flag: {arg}"));
                } else if cfg.repo_name.is_none() {
                    cfg.repo_name = Some(arg);
                } else {
                    return Err(format!("unexpected positional argument: {arg}"));
                }
            }
        }
    }
    Ok(cfg)
}

fn print_help() {
    eprintln!(
        "gitmake — zero-dependency, idempotent Git + GitHub repository bootstrapper\n\
         \n\
         USAGE:\n\
         \x20 gitmake [REPO_NAME] [OPTIONS]\n\
         \n\
         ARGS:\n\
         \x20 [REPO_NAME]               GitHub repository name (defaults to sanitized current folder name)\n\
         \n\
         OPTIONS (supports -, --, or / prefixes):\n\
         \x20 /public, --public           Create public GitHub repository (default)\n\
         \x20 /private, --private, -p     Create private GitHub repository\n\
         \x20 /desc <text>, -d <text>     Set GitHub repository description\n\
         \x20 /msg <text>, -m <text>      Initial commit message (default: \"Initial commit\")\n\
         \x20 /owner <user>, -o <user>    GitHub owner/org for fallback URL (default: ziggyware)\n\
         \x20 /no-gitignore               Skip .gitignore generation/merging\n\
         \x20 /dry-run, -n                Print planned steps without modifying disk or remote\n\
         \x20 /?, -h, --help              Show this help message"
    );
}

fn sanitize_repo_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
            prev_dash = ch == '-';
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with(['-', '.']) {
        out.pop();
    }
    while out.starts_with(['-', '.']) {
        out.remove(0);
    }
    out
}

fn resolve_repo_name(explicit: Option<&str>, cwd: &Path) -> Result<String, String> {
    let raw = match explicit {
        Some(name) => name.to_string(),
        None => cwd
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                format!(
                    "cannot infer repository name from path '{}'; pass an explicit name",
                    cwd.display()
                )
            })?
            .to_string(),
    };

    let sanitized = sanitize_repo_name(&raw);
    if sanitized.is_empty() {
        return Err(format!("invalid repository name derived from '{raw}'"));
    }
    Ok(sanitized)
}

fn scan_workspace(cwd: &Path) -> Result<u8, String> {
    let mut flags = 0u8;
    let entries = fs::read_dir(cwd).map_err(|e| format!("failed to scan directory: {e}"))?;

    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            flags |= SCAN_HAS_FILES;
            continue;
        };
        if name == ".git" {
            continue;
        }
        flags |= SCAN_HAS_FILES;

        if name.eq_ignore_ascii_case("Cargo.toml") {
            flags |= SCAN_HAS_CARGO;
        } else if name.eq_ignore_ascii_case("package.json") {
            flags |= SCAN_HAS_NODE;
        } else if name.eq_ignore_ascii_case("deno.json") || name.eq_ignore_ascii_case("deno.jsonc") {
            flags |= SCAN_HAS_DENO;
        } else if name.eq_ignore_ascii_case("pyproject.toml")
            || name.eq_ignore_ascii_case("requirements.txt")
        {
            flags |= SCAN_HAS_PYTHON;
        } else if name.eq_ignore_ascii_case("CMakeLists.txt") {
            flags |= SCAN_HAS_DOTNET_CPP;
        } else if let Some((_, ext)) = name.rsplit_once('.') {
            if ext.eq_ignore_ascii_case("csproj")
                || ext.eq_ignore_ascii_case("sln")
                || ext.eq_ignore_ascii_case("fsproj")
                || ext.eq_ignore_ascii_case("vcxproj")
            {
                flags |= SCAN_HAS_DOTNET_CPP;
            } else if ext.eq_ignore_ascii_case("py") {
                flags |= SCAN_HAS_PYTHON;
            }
        }
    }
    Ok(flags)
}

#[inline]
fn normalize_ignore_key(line: &str) -> &str {
    line.trim().trim_start_matches('/').trim_end_matches('/')
}

fn ensure_gitignore(cwd: &Path, scan_flags: u8, dry_run: bool) -> Result<(), String> {
    let mut desired: Vec<&'static str> = Vec::with_capacity(14);
    desired.extend_from_slice(REQUIRED_IGNORES);

    if (scan_flags & SCAN_HAS_NODE) != 0 {
        desired.push("dist/");
    }
    if (scan_flags & SCAN_HAS_DOTNET_CPP) != 0 {
        desired.push(".vs/");
        desired.push("*.user");
    }
    if (scan_flags & SCAN_HAS_PYTHON) != 0 {
        desired.push("__pycache__/");
        desired.push("*.py[cod]");
        desired.push(".venv/");
        desired.push("venv/");
    }

    let path = cwd.join(".gitignore");
    let existing = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("failed to read .gitignore: {e}")),
    };

    let existing_keys: Vec<&str> = existing
        .lines()
        .map(normalize_ignore_key)
        .filter(|k| !k.is_empty() && !k.starts_with('#'))
        .collect();

    let mut to_append = String::new();
    let mut added_count = 0usize;
    for rule in desired {
        let key = normalize_ignore_key(rule);
        if !existing_keys.contains(&key) {
            to_append.push_str(rule);
            to_append.push('\n');
            added_count += 1;
        }
    }

    if added_count == 0 {
        return Ok(());
    }

    eprintln!(
        "> {} .gitignore (+{} rule{})",
        if existing.is_empty() { "write" } else { "merge" },
        added_count,
        if added_count == 1 { "" } else { "s" }
    );

    if dry_run {
        return Ok(());
    }

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("failed to open .gitignore: {e}"))?;

    if !existing.is_empty() && !existing.ends_with('\n') {
        file.write_all(b"\n")
            .map_err(|e| format!("failed to write newline to .gitignore: {e}"))?;
    }
    file.write_all(to_append.as_bytes())
        .map_err(|e| format!("failed to append rules to .gitignore: {e}"))?;
    Ok(())
}

fn spawn_capture(bin: &str, args: &[&str], cwd: &Path) -> SpawnOutcome<Output> {
    match Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) if out.status.success() => SpawnOutcome::Ok(out),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            SpawnOutcome::Failed(format!("{bin} {} failed: {detail}", args.join(" ")))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => SpawnOutcome::NotFound,
        Err(e) => SpawnOutcome::Failed(format!("failed to spawn {bin}: {e}")),
    }
}

fn spawn_stream(bin: &str, args: &[&str], cwd: &Path, dry_run: bool) -> SpawnOutcome<()> {
    eprintln!("> {bin} {}", args.join(" "));
    if dry_run {
        return SpawnOutcome::Ok(());
    }
    match Command::new(bin).args(args).current_dir(cwd).status() {
        Ok(status) if status.success() => SpawnOutcome::Ok(()),
        Ok(status) => SpawnOutcome::Failed(format!(
            "{bin} {} exited with status {}",
            args.join(" "),
            status.code().unwrap_or(-1)
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => SpawnOutcome::NotFound,
        Err(e) => SpawnOutcome::Failed(format!("failed to spawn {bin}: {e}")),
    }
}

fn git_capture(args: &[&str], cwd: &Path) -> Result<String, String> {
    match spawn_capture("git", args, cwd) {
        SpawnOutcome::Ok(out) => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        SpawnOutcome::NotFound => Err(String::from("git is not installed or not on PATH")),
        SpawnOutcome::Failed(err) => Err(err),
    }
}

fn git_stream(args: &[&str], cwd: &Path, dry_run: bool) -> Result<(), String> {
    match spawn_stream("git", args, cwd, dry_run) {
        SpawnOutcome::Ok(()) => Ok(()),
        SpawnOutcome::NotFound => Err(String::from("git is not installed or not on PATH")),
        SpawnOutcome::Failed(err) => Err(err),
    }
}

fn ensure_git_identity(owner: &str, cwd: &Path, dry_run: bool) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    let has_name = git_capture(&["config", "user.name"], cwd)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if !has_name {
        git_stream(&["config", "user.name", owner], cwd, false)?;
    }
    let has_email = git_capture(&["config", "user.email"], cwd)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if !has_email {
        let fallback_email = format!("{owner}@users.noreply.github.com");
        git_stream(&["config", "user.email", &fallback_email], cwd, false)?;
    }
    Ok(())
}

fn probe_origin_state(cwd: &Path, dry_run: bool) -> Result<RemoteState, String> {
    if dry_run {
        return Ok(RemoteState::Missing);
    }
    if git_capture(&["remote", "get-url", "origin"], cwd).is_err() {
        return Ok(RemoteState::Missing);
    }
    // `git ls-remote --exit-code origin` returns:
    //   0 -> remote exists and has refs
    //   2 -> remote exists and is reachable, but empty (0 refs)
    // 128 -> remote does not exist or authentication/network failed
    match Command::new("git")
        .args(["ls-remote", "--exit-code", "origin"])
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if matches!(status.code(), Some(0) | Some(2)) => Ok(RemoteState::Reachable),
        Ok(_) => Ok(RemoteState::Unreachable),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(String::from("git is not installed or not on PATH"))
        }
        Err(e) => Err(format!("failed to spawn git: {e}")),
    }
}

fn execute(cfg: &Config) -> Result<(), String> {
    let cwd: PathBuf =
        env::current_dir().map_err(|e| format!("cannot read current directory: {e}"))?;
    let repo_name = resolve_repo_name(cfg.repo_name.as_deref(), &cwd)?;
    let mut scan_flags = scan_workspace(&cwd)?;

    let vis_label = match cfg.visibility {
        Visibility::Public => "public",
        Visibility::Private => "private",
    };
    eprintln!(
        "[gitmake] dir='{}' repo='{}/{}' ({vis_label})",
        cwd.display(),
        cfg.owner,
        repo_name
    );

    // 1. Initialize repository if needed
    let git_dir = cwd.join(".git");
    let branch = if !git_dir.exists() {
        git_stream(&["init", "-b", "main"], &cwd, cfg.dry_run)?;
        String::from("main")
    } else if cfg.dry_run {
        String::from("main")
    } else {
        let current = git_capture(&["branch", "--show-current"], &cwd)?;
        if current.is_empty() {
            String::from("main")
        } else {
            current
        }
    };

    ensure_git_identity(&cfg.owner, &cwd, cfg.dry_run)?;

    // 2. Idempotently ensure node_modules, obj, bin, target, .env (+ stack rules) are in .gitignore
    if !cfg.no_gitignore {
        ensure_gitignore(&cwd, scan_flags, cfg.dry_run)?;
        scan_flags |= SCAN_HAS_FILES;
    }

    // 3. Ensure at least one file exists so initial commit cannot fail on an empty directory
    if (scan_flags & SCAN_HAS_FILES) == 0 {
        let readme_path = cwd.join("README.md");
        eprintln!("> write README.md");
        if !cfg.dry_run {
            fs::write(&readme_path, format!("# {repo_name}\n"))
                .map_err(|e| format!("failed to write README.md: {e}"))?;
        }
    }

    // 4. Self-heal any prematurely staged/tracked build directories from the index (keeps files on disk)
    if !cfg.no_gitignore && !cfg.dry_run {
        let _ = spawn_capture(
            "git",
            &[
                "rm",
                "-r",
                "--cached",
                "--ignore-unmatch",
                "node_modules",
                "obj",
                "bin",
                "target",
            ],
            &cwd,
        );
    }

    // 5. Stage & commit if HEAD is missing or staged changes exist
    git_stream(&["add", "-A"], &cwd, cfg.dry_run)?;
    let has_head = !cfg.dry_run && git_capture(&["rev-parse", "--verify", "HEAD"], &cwd).is_ok();
    let has_staged =
        cfg.dry_run || !git_capture(&["diff", "--cached", "--name-only"], &cwd)?.is_empty();

    if !has_head || has_staged {
        git_stream(&["commit", "-m", &cfg.message], &cwd, cfg.dry_run)?;
    } else {
        eprintln!("[gitmake] working tree clean; skipping commit");
    }

    // 6. Verify existing origin reachability (handles empty remote repos via exit code 2); self-heal dead origin
    match probe_origin_state(&cwd, cfg.dry_run)? {
        RemoteState::Reachable => {
            git_stream(&["push", "-u", "origin", &branch], &cwd, cfg.dry_run)?;
        }
        state @ (RemoteState::Missing | RemoteState::Unreachable) => {
            if matches!(state, RemoteState::Unreachable) {
                eprintln!("[gitmake] existing 'origin' remote is unreachable; recreating via gh");
                git_stream(&["remote", "remove", "origin"], &cwd, cfg.dry_run)?;
            }

            let vis_flag = match cfg.visibility {
                Visibility::Public => "--public",
                Visibility::Private => "--private",
            };
            let mut gh_args: Vec<&str> = vec![
                "repo",
                "create",
                &repo_name,
                vis_flag,
                "--source=.",
                "--remote=origin",
                "--push",
            ];
            if let Some(desc) = cfg.description.as_deref() {
                gh_args.push("--description");
                gh_args.push(desc);
            }

            match spawn_stream("gh", &gh_args, &cwd, cfg.dry_run) {
                SpawnOutcome::Ok(()) => {}
                SpawnOutcome::NotFound => {
                    let remote_url = format!("https://github.com/{}/{}.git", cfg.owner, repo_name);
                    git_stream(&["remote", "add", "origin", &remote_url], &cwd, cfg.dry_run)?;
                    if let Err(err) =
                        git_stream(&["push", "-u", "origin", &branch], &cwd, cfg.dry_run)
                    {
                        return Err(format!(
                            "{err}\n[gitmake] 'gh' CLI not found; create an empty repo at https://github.com/new named '{repo_name}' and re-run 'gitmake'"
                        ));
                    }
                }
                SpawnOutcome::Failed(err) => return Err(err),
            }
        }
    }

    eprintln!(
        "[gitmake] synced -> https://github.com/{}/{}",
        cfg.owner, repo_name
    );
    Ok(())
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[gitmake] error: {err}\nRun 'gitmake /?' for usage.");
            std::process::exit(2);
        }
    };

    if cfg.help {
        print_help();
        return;
    }

    if let Err(err) = execute(&cfg) {
        eprintln!("[gitmake] {err}");
        std::process::exit(1);
    }
}