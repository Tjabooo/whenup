//! whenup: queue shell jobs for machines that are offline; they run when the machine comes back.
//!
//! The queue is a plain git repository (any remote you can push to). Jobs are JSON files under
//! pending/<machine>/; when a machine runs one it moves the file to done/<machine>/ with the result
//! and pushes, so every other machine can see what happened.

use std::fs;
use std::io::{IsTerminal, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;
use clap::{Parser, Subcommand};
use serde_json::{Map, Value, json};

/// Characters of job output stored in the queue.
const OUTPUT_KEEP: usize = 8000;

/// A fatal, user-facing error ("whenup: <message>", exit 1).
struct Die(String);

type Res<T> = Result<T, Die>;

fn die<T>(msg: impl Into<String>) -> Res<T> {
    Err(Die(msg.into()))
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn env_path(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(fallback))
}

fn config_path() -> PathBuf {
    env_path("WHENUP_CONFIG", ".config/whenup/config.toml")
}

fn data_dir() -> PathBuf {
    env_path("WHENUP_DATA", ".local/share/whenup")
}

fn state_dir() -> PathBuf {
    env_path("WHENUP_STATE", ".local/state/whenup")
}

fn repo_dir() -> PathBuf {
    data_dir().join("queue")
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return "localhost".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn now() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

// ── config ──────────────────────────────────────────────────────────────────

struct Config {
    name: String,
    aliases: Vec<String>,
    queue: String,
    notify: bool,
    shell: String,
    timeout: u64,
    branch: String,
    upload_pack: Option<String>,
    receive_pack: Option<String>,
}

fn load_config() -> Res<Config> {
    let path = config_path();
    let table: toml::Table = if path.exists() {
        let text = fs::read_to_string(&path).map_err(|e| Die(format!("{}: {e}", path.display())))?;
        text.parse().map_err(|e| Die(format!("{}: {e}", path.display())))?
    } else {
        toml::Table::new()
    };
    let s = |k: &str| table.get(k).and_then(|v| v.as_str()).map(String::from);
    let cfg = Config {
        name: s("name").unwrap_or_else(hostname),
        aliases: table
            .get("aliases")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default(),
        queue: s("queue").unwrap_or_default(),
        notify: table.get("notify").and_then(|v| v.as_bool()).unwrap_or(true),
        shell: s("shell").unwrap_or_else(|| "bash".into()),
        timeout: table.get("timeout").and_then(|v| v.as_integer()).map(|t| t.max(1) as u64).unwrap_or(1800),
        branch: s("branch").unwrap_or_else(|| "main".into()),
        upload_pack: s("upload_pack").filter(|v| !v.is_empty()),
        receive_pack: s("receive_pack").filter(|v| !v.is_empty()),
    };
    if cfg.queue.is_empty() {
        return die(format!("no queue configured: run `whenup init <git-remote>` (config: {})", path.display()));
    }
    Ok(cfg)
}

impl Config {
    fn names(&self) -> Vec<&str> {
        std::iter::once(self.name.as_str()).chain(self.aliases.iter().map(String::as_str)).collect()
    }
}

fn write_config(queue: &str, name: &str, aliases: &[String], windows_host: bool) -> Res<()> {
    let path = config_path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let q = |v: &str| Value::from(v).to_string();
    let mut lines = vec![
        "# whenup config: see https://github.com/Tjabooo/whenup#configuration".to_string(),
        format!("queue = {}", q(queue)),
        format!("name = {}", q(name)),
        format!("aliases = [{}]", aliases.iter().map(|a| q(a)).collect::<Vec<_>>().join(", ")),
        "notify = true".into(),
        "shell = \"bash\"".into(),
        "timeout = 1800".into(),
    ];
    if windows_host {
        // Windows OpenSSH runs cmd.exe, which keeps git's quotes; PowerShell strips them
        lines.push("upload_pack = \"powershell git-upload-pack\"".into());
        lines.push("receive_pack = \"powershell git-receive-pack\"".into());
    }
    lines.push(String::new());
    fs::write(&path, lines.join("\n")).map_err(|e| Die(format!("{}: {e}", path.display())))
}

// ── git ─────────────────────────────────────────────────────────────────────

fn git_cmd() -> Command {
    let mut c = Command::new("git");
    c.env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        c.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=8");
    }
    c.stdin(Stdio::null());
    c
}

/// `git -C <queue> args…`; Err (after printing git's message) if it fails.
fn git(args: &[&str]) -> Res<Output> {
    let out = git_try(args);
    if !out.status.success() {
        let err = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr }).trim().to_string();
        eprintln!("{err}");
        return die(format!("git {} failed", args.join(" ")));
    }
    Ok(out)
}

/// The same, but failures are the caller's business.
fn git_try(args: &[&str]) -> Output {
    git_cmd().arg("-C").arg(repo_dir()).args(args).output().unwrap_or_else(|e| Output {
        status: std::os::unix::process::ExitStatusExt::from_raw(127 << 8),
        stdout: Vec::new(),
        stderr: format!("can't run git: {e}").into_bytes(),
    })
}

fn ensure_clone(cfg: &Config) -> Res<()> {
    let repo = repo_dir();
    if repo.join(".git").exists() {
        return Ok(());
    }
    if let Some(dir) = repo.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let mut c = git_cmd();
    c.args(["clone", "-q"]);
    if let Some(up) = &cfg.upload_pack {
        c.args(["-u", up]);
    }
    let out = c.arg(&cfg.queue).arg(&repo).output().map_err(|e| Die(format!("can't run git: {e}")))?;
    if !out.status.success() {
        return die(format!("could not clone the queue {}:\n{}", cfg.queue, String::from_utf8_lossy(&out.stderr).trim()));
    }
    // e.g. "powershell git-upload-pack" for Windows OpenSSH hosts
    if let Some(up) = &cfg.upload_pack {
        git(&["config", "remote.origin.uploadpack", up])?;
    }
    if let Some(rp) = &cfg.receive_pack {
        git(&["config", "remote.origin.receivepack", rp])?;
    }
    git(&["config", "user.name", &format!("whenup@{}", cfg.name)])?;
    git(&["config", "user.email", "whenup@localhost"])?;
    if !git_try(&["rev-parse", "--verify", "HEAD"]).status.success() {
        // empty remote
        git(&["checkout", "-q", "-b", &cfg.branch])?;
        let readme = "# whenup queue\n\nJobs for [whenup](https://github.com/Tjabooo/whenup). \
                      `pending/<machine>/` waits, `done/<machine>/` ran.\n";
        fs::write(repo.join("README.md"), readme).map_err(|e| Die(e.to_string()))?;
        git(&["add", "README.md"])?;
        git(&["commit", "-q", "-m", "whenup: new queue"])?;
        git(&["push", "-q", "-u", "origin", "HEAD"])?;
    }
    Ok(())
}

/// Pull the queue. With wait > 0, keep retrying (the network may still be coming up at boot).
fn sync(cfg: &Config, wait: u64) -> Res<bool> {
    ensure_clone(cfg)?;
    let deadline = Instant::now() + Duration::from_secs(wait);
    loop {
        if git_try(&["pull", "-q", "--rebase", "-X", "theirs"]).status.success() {
            return Ok(true);
        }
        git_try(&["rebase", "--abort"]);
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn publish(message: &str) -> Res<bool> {
    git(&["add", "-A"])?; // the queue repo holds only whenup files
    if !git_try(&["diff", "--cached", "--quiet"]).status.success() {
        git(&["commit", "-q", "-m", message])?;
    }
    let ahead = git_try(&["rev-list", "--count", "@{u}..HEAD"]);
    if ahead.status.success() && String::from_utf8_lossy(&ahead.stdout).trim() == "0" {
        return Ok(true);
    }
    for _ in 0..4 {
        if git_try(&["push", "-q"]).status.success() {
            return Ok(true);
        }
        git_try(&["pull", "-q", "--rebase", "-X", "theirs"]);
        git_try(&["rebase", "--abort"]);
    }
    eprintln!("whenup: couldn't push yet; the change is committed locally and goes out on the next run");
    Ok(false)
}

// ── jobs ────────────────────────────────────────────────────────────────────

type Job = Map<String, Value>;

fn field<'a>(job: &'a Job, key: &str) -> &'a str {
    job.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Jobs in pending/ or done/ (optionally for one target), sorted by file name = queue order.
fn all_jobs(state: &str, target: Option<&str>) -> Vec<(PathBuf, Job)> {
    let base = repo_dir().join(state);
    let mut files: Vec<PathBuf> = Vec::new();
    let dirs: Vec<PathBuf> = match target {
        Some(t) => vec![base.join(t)],
        None => fs::read_dir(&base).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect(),
    };
    for dir in dirs {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "json") && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))
            {
                files.push(p);
            }
        }
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    files
        .into_iter()
        .filter_map(|f| match fs::read_to_string(&f).ok().and_then(|t| serde_json::from_str::<Job>(&t).ok()) {
            Some(job) => Some((f, job)),
            None => {
                eprintln!("whenup: skipping unreadable {}", f.display());
                None
            }
        })
        .collect()
}

fn find_job(id: &str) -> Res<(PathBuf, Job, &'static str)> {
    for state in ["pending", "done"] {
        for (path, job) in all_jobs(state, None) {
            let jid = field(&job, "id");
            if jid == id || jid.ends_with(id) {
                return Ok((path, job, state));
            }
        }
    }
    die(format!("no job {id}"))
}

fn write_job(path: &Path, job: &Job) -> Res<()> {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let text = serde_json::to_string_pretty(job).map_err(|e| Die(e.to_string()))? + "\n";
    fs::write(path, text).map_err(|e| Die(format!("{}: {e}", path.display())))
}

fn notify(cfg: &Config, title: &str, body: &str, urgent: bool) {
    if !cfg.notify {
        return;
    }
    let _ = Command::new("notify-send")
        .args(["-a", "whenup", "-u", if urgent { "critical" } else { "normal" }, title, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Python's shlex.quote.
fn shell_quote(s: &str) -> String {
    let safe = |c: char| c.is_alphanumeric() || c == '_' || "@%+=:,./-".contains(c);
    if !s.is_empty() && s.chars().all(safe) { s.to_string() } else { format!("'{}'", s.replace('\'', "'\"'\"'")) }
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).is_err() {
        let n = Instant::now().elapsed().as_nanos() ^ u128::from(std::process::id());
        buf.iter_mut().enumerate().for_each(|(i, b)| *b = (n >> (i * 8)) as u8);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn fmt_job(job: &Job, state: &str) -> String {
    let r = job.get("result").and_then(Value::as_object);
    let mark = if state == "pending" {
        "…"
    } else if r.is_some_and(|r| r.get("status").and_then(Value::as_str) == Some("ok")) {
        "✓"
    } else {
        "✗"
    };
    let when_full = r.and_then(|r| r.get("finished")).and_then(Value::as_str).unwrap_or(field(job, "created"));
    let when: String = when_full.chars().take(16).collect::<String>().replace('T', " ");
    format!("{mark} {}  {:<12} {when}  {}", field(job, "id"), field(job, "target"), field(job, "title"))
}

// ── running a job ───────────────────────────────────────────────────────────

/// Run the script with stdout+stderr merged, killed after `timeout` seconds.
fn run_job(cfg: &Config, job: &Job) -> Value {
    let cwd = {
        let raw = job.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()).unwrap_or("~");
        let p = if raw == "~" {
            home()
        } else if let Some(rest) = raw.strip_prefix("~/") {
            home().join(rest)
        } else {
            PathBuf::from(raw)
        };
        if p.is_dir() { p } else { home() }
    };
    let timeout = job.get("timeout").and_then(Value::as_u64).filter(|t| *t > 0).unwrap_or(cfg.timeout);
    let path = format!("{}/.local/bin:{}", home().display(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()));
    let started = now();
    let t0 = Instant::now();
    let (code, mut output) = match std::io::pipe() {
        Err(e) => (127, format!("[whenup: couldn't start {}: {e}]", cfg.shell)),
        Ok((reader, writer)) => {
            let child = Command::new(&cfg.shell)
                .arg("-c")
                .arg(field(job, "script"))
                .current_dir(&cwd)
                .env("WHENUP_JOB", field(job, "id"))
                .env("WHENUP_TARGET", field(job, "target"))
                .env("PATH", path)
                .stdin(Stdio::null())
                .stdout(writer.try_clone().map(Stdio::from).unwrap_or(Stdio::null()))
                .stderr(Stdio::from(writer))
                .spawn();
            match child {
                Err(e) => (127, format!("[whenup: couldn't start {}: {e}]", cfg.shell)),
                Ok(mut child) => {
                    let buf = Arc::new(Mutex::new(Vec::new()));
                    let sink = buf.clone();
                    let mut reader = reader;
                    let reading = std::thread::spawn(move || {
                        let mut chunk = [0u8; 8192];
                        while let Ok(n) = reader.read(&mut chunk) {
                            if n == 0 {
                                break;
                            }
                            if let Ok(mut b) = sink.lock() {
                                b.extend_from_slice(&chunk[..n]);
                            }
                        }
                    });
                    let deadline = t0 + Duration::from_secs(timeout);
                    let status = loop {
                        match child.try_wait() {
                            Ok(Some(s)) => break Some(s),
                            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                            _ => {
                                let _ = child.kill();
                                let _ = child.wait();
                                break None;
                            }
                        }
                    };
                    // the pipe closes when the last writer (maybe a background grandchild) exits
                    let grace = Instant::now() + Duration::from_secs(if status.is_some() { 30 } else { 2 });
                    while !reading.is_finished() && Instant::now() < grace {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let text = String::from_utf8_lossy(&buf.lock().map(|b| b.clone()).unwrap_or_default()).into_owned();
                    match status {
                        Some(s) => (
                            s.code().unwrap_or_else(|| 128 + std::os::unix::process::ExitStatusExt::signal(&s).unwrap_or(0)),
                            text,
                        ),
                        None => (124, text + "\n[whenup: timed out]"),
                    }
                }
            }
        }
    };
    let chars = output.chars().count();
    if chars > OUTPUT_KEEP {
        output = format!("[…]\n{}", output.chars().skip(chars - OUTPUT_KEEP).collect::<String>());
    }
    let seconds = (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    json!({
        "ran_on": cfg.name, "started": started, "finished": now(), "seconds": seconds, "exit": code,
        "status": if code == 0 { "ok" } else { "failed" }, "output": output,
    })
}

// ── commands ────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "whenup",
    version,
    about = "whenup: queue shell jobs for machines that are offline; they run when the machine comes back."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// point this machine at a queue (any git remote)
    Init {
        queue: String,
        /// this machine's name in the queue (default: hostname)
        #[arg(long)]
        name: Option<String>,
        /// another name jobs can use for this machine
        #[arg(long)]
        alias: Vec<String>,
        /// the queue lives on a Windows OpenSSH server
        #[arg(long)]
        windows_host: bool,
        #[arg(long)]
        force: bool,
    },
    /// queue a job for one or more machines (comma-separated)
    Add {
        target: String,
        #[arg(short, long)]
        title: Option<String>,
        /// run this script file
        #[arg(short, long)]
        file: Option<PathBuf>,
        /// working directory on the target (default ~)
        #[arg(short = 'C', long)]
        cwd: Option<String>,
        /// seconds before the job is killed
        #[arg(long)]
        timeout: Option<u64>,
        /// if the target is up, make it run now over SSH
        #[arg(long)]
        kick: bool,
        /// the job itself, after `--`
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// run the jobs waiting for this machine (the timer calls this)
    Run {
        /// keep retrying the queue this many seconds
        #[arg(long, default_value_t = 0)]
        wait: u64,
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// show waiting jobs (and recent results)
    #[command(alias = "ls")]
    List {
        target: Option<String>,
        /// also show the last N results
        #[arg(short, long, default_value_t = 5, value_name = "N")]
        done: usize,
    },
    /// show a job's script and output
    Show {
        /// job id (or its unique ending)
        id: String,
    },
    /// remove a job that hasn't run
    Cancel {
        /// job id (or its unique ending)
        id: String,
    },
    /// queue a job that already ran again
    Retry {
        /// job id (or its unique ending)
        id: String,
    },
    /// ask an online machine to run its queue now (SSH)
    Kick { target: String },
    /// this machine's queue, timer and last run
    Status,
    /// install the systemd user timer
    InstallTimer,
}

fn kick(target: &str) {
    let ok = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=4", target])
        .arg("systemctl --user start --no-block whenup.service || ~/.local/bin/whenup run")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    println!("{target}: {}", if ok { "online, running now" } else { "offline, runs when it's back" });
}

fn cmd_add(
    target: &str,
    title: Option<String>,
    file: Option<PathBuf>,
    cwd: Option<String>,
    timeout: Option<u64>,
    do_kick: bool,
    command: Vec<String>,
) -> Res<()> {
    let cfg = load_config()?;
    let script = if let Some(f) = file {
        fs::read_to_string(&f).map_err(|e| Die(format!("{}: {e}", f.display())))?
    } else if !command.is_empty() {
        if command.len() == 1 { command[0].clone() } else { command.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ") }
    } else if !std::io::stdin().is_terminal() {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map_err(|e| Die(e.to_string()))?;
        s
    } else {
        return die("give the job as `-- command ...`, `-f script.sh`, or on stdin");
    };
    let script = script.trim_end().to_string() + "\n";
    if script.trim().is_empty() {
        return die("empty job");
    }
    if !sync(&cfg, 0)? {
        eprintln!("whenup: couldn't reach the queue, the job is queued locally and goes out on the next push");
    }
    let stamp: String = Local::now().format("%Y%m%dT%H%M%S%6f").to_string().chars().take(18).collect(); // ms: ids sort in queue order
    let targets: Vec<&str> = target.split(',').collect();
    let default_title: String = script.trim().lines().next().unwrap_or("").chars().take(72).collect();
    for t in &targets {
        let id = format!("{stamp}-{}", random_hex(2));
        let mut job = Job::new();
        job.insert("id".into(), json!(id));
        job.insert("target".into(), json!(t));
        job.insert("title".into(), json!(title.clone().unwrap_or_else(|| default_title.clone())));
        job.insert("script".into(), json!(script));
        job.insert("cwd".into(), json!(cwd.clone().unwrap_or_else(|| "~".into())));
        job.insert("timeout".into(), json!(timeout.unwrap_or(cfg.timeout)));
        job.insert("created".into(), json!(now()));
        job.insert("from".into(), json!(cfg.name));
        write_job(&repo_dir().join("pending").join(t).join(format!("{id}.json")), &job)?;
        println!("queued {id} for {t}: {}", field(&job, "title"));
    }
    publish(&format!("queue: {} → {target}", title.as_deref().unwrap_or("job")))?;
    if do_kick {
        targets.iter().for_each(|t| kick(t));
    }
    Ok(())
}

fn cmd_run(wait: u64, dry_run: bool) -> Res<()> {
    let cfg = load_config()?;
    let state = state_dir();
    let _ = fs::create_dir_all(&state);
    let lock = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(state.join("run.lock"))
        .map_err(|e| Die(e.to_string()))?;
    // SAFETY: flock on a descriptor we own; held until `lock` drops at the end of the run.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        println!("whenup: another run is in progress");
        return Ok(());
    }
    let online = sync(&cfg, wait)?;
    if !online {
        eprintln!("whenup: queue unreachable, running whatever was already pulled");
    }
    let mut jobs: Vec<(PathBuf, Job)> = cfg.names().iter().flat_map(|n| all_jobs("pending", Some(n))).collect();
    jobs.sort_by(|a, b| field(&a.1, "id").cmp(field(&b.1, "id")));
    let (mut ran, mut failed) = (0, 0);
    for (path, job) in jobs.iter_mut() {
        if dry_run {
            let from = job.get("from").and_then(Value::as_str).unwrap_or("?");
            println!("would run {} ({}) from {from}", field(job, "id"), field(job, "title"));
            continue;
        }
        println!("running {}: {}", field(job, "id"), field(job, "title"));
        let result = run_job(&cfg, job);
        job.insert("result".into(), result.clone());
        let done = repo_dir().join("done").join(field(job, "target")).join(path.file_name().unwrap_or_default());
        write_job(&done, job)?;
        let _ = fs::remove_file(&*path);
        ran += 1;
        let ok = result["status"] == "ok";
        failed += usize::from(!ok);
        println!("  {} (exit {}, {} s)", result["status"].as_str().unwrap_or(""), result["exit"], py_float(&result["seconds"]));
        // commit each result right away, so a crash or power cut can't run a job twice
        git(&["add", "-A"])?;
        git_try(&[
            "commit",
            "-q",
            "-m",
            &format!("{}: {} on {}", if ok { "ran" } else { "failed" }, field(job, "title"), cfg.name),
        ]);
    }
    let _ = fs::write(state.join("last-run"), now() + "\n");
    if ran > 0 {
        publish(&format!("results from {}", cfg.name))?;
        let title = format!("whenup ran {ran} queued job{}", if ran == 1 { "" } else { "s" });
        let body: Vec<String> = jobs
            .iter()
            .map(|(_, j)| {
                let ok = j.get("result").and_then(|r| r.get("status")).and_then(Value::as_str) == Some("ok");
                format!("{} {}", if ok { "✓" } else { "✗" }, field(j, "title"))
            })
            .collect();
        let title = if failed > 0 { format!("{title}, {failed} failed") } else { title };
        notify(&cfg, &title, &body.join("\n"), failed > 0);
    } else if online {
        publish(&format!("results from {}", cfg.name))?; // flush anything left from an offline run
    }
    Ok(())
}

/// Seconds as Python printed them (12.0, not 12).
fn py_float(v: &Value) -> String {
    match v.as_f64() {
        Some(f) if f.fract() == 0.0 => format!("{f:.1}"),
        Some(f) => f.to_string(),
        None => v.to_string(),
    }
}

fn cmd_list(target: Option<String>, n_done: usize) -> Res<()> {
    let cfg = load_config()?;
    if !sync(&cfg, 0)? {
        eprintln!("whenup: queue unreachable, showing the last copy");
    }
    let pending = all_jobs("pending", target.as_deref());
    for (_, job) in &pending {
        println!("{}", fmt_job(job, "pending"));
    }
    if pending.is_empty() {
        println!("nothing waiting{}", target.as_ref().map(|t| format!(" for {t}")).unwrap_or_default());
    }
    let mut done = all_jobs("done", target.as_deref());
    let finished = |j: &Job| j.get("result").and_then(|r| r.get("finished")).and_then(Value::as_str).unwrap_or("").to_string();
    done.sort_by_key(|(_, j)| finished(j));
    if !done.is_empty() && n_done > 0 {
        println!();
        for (_, job) in &done[done.len().saturating_sub(n_done)..] {
            println!("{}", fmt_job(job, "done"));
        }
    }
    Ok(())
}

fn cmd_show(id: &str) -> Res<()> {
    let cfg = load_config()?;
    sync(&cfg, 0)?;
    let (_, job, state) = find_job(id)?;
    println!("{}", fmt_job(&job, state));
    let from = job.get("from").and_then(Value::as_str).unwrap_or("?");
    let cwd = job.get("cwd").and_then(Value::as_str).unwrap_or("~");
    println!("  from {from} at {}, cwd {cwd}\n", field(&job, "created"));
    println!("{}", field(&job, "script").trim_end());
    if let Some(r) = job.get("result").and_then(Value::as_object) {
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
        let exit = r.get("exit").map(Value::to_string).unwrap_or_default();
        let secs = r.get("seconds").map(py_float).unwrap_or_default();
        println!("\n── {} on {} at {} (exit {exit}, {secs} s) ──", s("status"), s("ran_on"), s("finished"));
        let out = s("output").trim_end();
        println!("{}", if out.is_empty() { "(no output)" } else { out });
    }
    Ok(())
}

fn cmd_cancel(id: &str) -> Res<()> {
    let cfg = load_config()?;
    sync(&cfg, 0)?;
    let (path, job, state) = find_job(id)?;
    if state != "pending" {
        return die(format!("{} already ran", field(&job, "id")));
    }
    let _ = fs::remove_file(&path);
    publish(&format!("cancel: {} → {}", field(&job, "title"), field(&job, "target")))?;
    println!("cancelled {}", field(&job, "id"));
    Ok(())
}

fn cmd_retry(id: &str) -> Res<()> {
    let cfg = load_config()?;
    sync(&cfg, 0)?;
    let (path, mut job, state) = find_job(id)?;
    if state != "done" {
        return die(format!("{} hasn't run yet", field(&job, "id")));
    }
    let result = job.shift_remove("result").unwrap_or(Value::Null);
    match job.entry("history").or_insert_with(|| json!([])) {
        Value::Array(h) => h.push(result),
        other => *other = json!([result]),
    }
    let new = repo_dir().join("pending").join(field(&job, "target")).join(path.file_name().unwrap_or_default());
    write_job(&new, &job)?;
    let _ = fs::remove_file(&path);
    publish(&format!("retry: {} → {}", field(&job, "title"), field(&job, "target")))?;
    println!("{} queued again for {}", field(&job, "id"), field(&job, "target"));
    Ok(())
}

fn cmd_status() -> Res<()> {
    let cfg = load_config()?;
    let reachable = sync(&cfg, 0)?;
    let last = fs::read_to_string(state_dir().join("last-run")).map(|s| s.trim().to_string()).unwrap_or_else(|_| "never".into());
    let mine: usize = cfg.names().iter().map(|n| all_jobs("pending", Some(n)).len()).sum();
    let timer = Command::new("systemctl").args(["--user", "is-active", "whenup.timer"]).stdin(Stdio::null()).output();
    let timer = timer.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let also = if cfg.aliases.is_empty() { String::new() } else { format!(" (also {})", cfg.aliases.join(", ")) };
    println!("machine   {}{also}", cfg.name);
    println!("queue     {} ({})", cfg.queue, if reachable { "reachable" } else { "UNREACHABLE" });
    println!("timer     {}", if timer.is_empty() { "not installed" } else { &timer });
    println!("last run  {last}");
    println!("waiting   {mine} here, {} in total", all_jobs("pending", None).len());
    Ok(())
}

const TIMER: &str = "[Unit]
Description=whenup: check the queue at boot and every 10 minutes

[Timer]
OnBootSec=45s
OnUnitActiveSec=10min
RandomizedDelaySec=20s

[Install]
WantedBy=timers.target
";

fn cmd_install_timer() -> Res<()> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).map_err(|e| Die(e.to_string()))?;
    let units = home().join(".config/systemd/user");
    fs::create_dir_all(&units).map_err(|e| Die(e.to_string()))?;
    let service = format!(
        "[Unit]\nDescription=whenup: run jobs queued for this machine while it was offline\nWants=network-online.target\n\
         After=network-online.target\n\n[Service]\nType=oneshot\nExecStart={} run --wait 120\nNice=5\n",
        exe.display()
    );
    fs::write(units.join("whenup.service"), service).map_err(|e| Die(e.to_string()))?;
    fs::write(units.join("whenup.timer"), TIMER).map_err(|e| Die(e.to_string()))?;
    for args in [&["--user", "daemon-reload"][..], &["--user", "enable", "--now", "whenup.timer"]] {
        let ok = Command::new("systemctl").args(args).status().is_ok_and(|s| s.success());
        if !ok {
            return die(format!("systemctl {} failed", args.join(" ")));
        }
    }
    println!("whenup: timer enabled ({}/whenup.timer); `loginctl enable-linger` makes it run before you log in", units.display());
    Ok(())
}

fn cmd_init(queue: &str, name: Option<String>, alias: Vec<String>, windows_host: bool, force: bool) -> Res<()> {
    let name = name.unwrap_or_else(hostname);
    let aliases: Vec<String> = alias.into_iter().filter(|a| *a != name).collect();
    if config_path().exists() && !force {
        return die(format!("{} exists (use --force to overwrite)", config_path().display()));
    }
    write_config(queue, &name, &aliases, windows_host)?;
    let cfg = load_config()?;
    ensure_clone(&cfg)?;
    let also = if aliases.is_empty() { String::new() } else { format!(" (also {})", aliases.join(", ")) };
    println!("whenup: this machine is '{name}'{also}");
    println!("whenup: queue {queue} cloned to {}", repo_dir().display());
    println!("whenup: run `whenup install-timer` so jobs run at boot and every 10 minutes");
    Ok(())
}

fn main() -> ExitCode {
    // SAFETY: restoring the default SIGPIPE before any threads exist (`whenup list | head`).
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let cli = Cli::parse();
    let result = match cli.cmd {
        Cmd::Init { queue, name, alias, windows_host, force } => cmd_init(&queue, name, alias, windows_host, force),
        Cmd::Add { target, title, file, cwd, timeout, kick, command } => {
            cmd_add(&target, title, file, cwd, timeout, kick, command)
        }
        Cmd::Run { wait, dry_run } => cmd_run(wait, dry_run),
        Cmd::List { target, done } => cmd_list(target, done),
        Cmd::Show { id } => cmd_show(&id),
        Cmd::Cancel { id } => cmd_cancel(&id),
        Cmd::Retry { id } => cmd_retry(&id),
        Cmd::Kick { target } => {
            target.split(',').for_each(kick);
            Ok(())
        }
        Cmd::Status => cmd_status(),
        Cmd::InstallTimer => cmd_install_timer(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Die(msg)) => {
            eprintln!("whenup: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_like_shlex() {
        assert_eq!(shell_quote("echo"), "echo");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
    }

    #[test]
    fn job_lines() {
        let job: Job = serde_json::from_value(json!({"id": "20261110T120000123-ab12", "target": "laptop",
            "title": "hello", "created": "2026-11-10T12:00:00+01:00"}))
        .unwrap();
        assert_eq!(fmt_job(&job, "pending"), "… 20261110T120000123-ab12  laptop       2026-11-10 12:00  hello");
        assert_eq!(py_float(&json!(3.0)), "3.0");
        assert_eq!(py_float(&json!(0.1)), "0.1");
    }
}
