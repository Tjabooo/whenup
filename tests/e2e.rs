//! End-to-end tests: a local bare repo as the queue, two simulated machines.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Machine {
    root: PathBuf,
}

impl Machine {
    fn new(base: &Path, name: &str, queue: &Path, aliases: &[&str]) -> Machine {
        let root = base.join(name);
        fs::create_dir_all(&root).unwrap();
        let m = Machine { root };
        let mut args = vec!["init".to_string(), queue.display().to_string(), "--name".into(), name.into()];
        for a in aliases {
            args.extend(["--alias".to_string(), a.to_string()]);
        }
        m.run(&args.iter().map(String::as_str).collect::<Vec<_>>());
        let cfg = m.root.join("config.toml");
        let text = fs::read_to_string(&cfg).unwrap().replace("notify = true", "notify = false");
        fs::write(cfg, text).unwrap();
        m
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_whenup"));
        c.args(args)
            .env("HOME", &self.root)
            .env("WHENUP_CONFIG", self.root.join("config.toml"))
            .env("WHENUP_DATA", self.root.join("data"))
            .env("WHENUP_STATE", self.root.join("state"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_COMMITTER_NAME", "t");
        c
    }

    fn check(&self, args: &[&str], out: Output) -> String {
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "whenup {} failed:\n{text}\n{}", args.join(" "), String::from_utf8_lossy(&out.stderr));
        text
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.cmd(args).stdin(Stdio::null()).output().unwrap();
        self.check(args, out)
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> String {
        let mut child = self.cmd(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        self.check(args, out)
    }

    fn queue(&self) -> PathBuf {
        self.root.join("data/queue")
    }
}

struct World {
    tmp: PathBuf,
    bare: PathBuf,
    desk: Machine,
    laptop: Machine,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn world(tag: &str) -> World {
    let tmp = std::env::temp_dir().join(format!("whenup-e2e-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let bare = tmp.join("queue.git");
    assert!(Command::new("git").args(["init", "-q", "--bare", "-b", "main"]).arg(&bare).status().unwrap().success());
    let desk = Machine::new(&tmp, "desk", &bare, &[]);
    let laptop = Machine::new(&tmp, "laptop", &bare, &["unit"]);
    World { tmp, bare, desk, laptop }
}

fn jsons(dir: &Path) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(jsons(&p));
        } else if p.extension().is_some_and(|x| x == "json") {
            out.push(serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap());
        }
    }
    out
}

#[test]
fn job_runs_on_target_and_result_comes_back() {
    let w = world("a");
    w.desk.run(&["add", "laptop", "-t", "hello", "--", "sh", "-c", "echo hi from $WHENUP_TARGET > out.txt; cat out.txt"]);
    assert!(w.desk.run(&["list"]).contains("hello"));
    assert!(w.desk.run(&["list", "desk"]).contains("nothing waiting"));

    w.desk.run(&["run"]); // not for desk: nothing happens
    assert!(!w.desk.root.join("out.txt").exists());

    let out = w.laptop.run(&["run"]);
    assert!(out.contains("ok (exit 0"), "{out}");
    assert_eq!(fs::read_to_string(w.laptop.root.join("out.txt")).unwrap(), "hi from laptop\n");

    let listing = w.desk.run(&["list"]);
    assert!(listing.contains("nothing waiting") && listing.contains('✓'), "{listing}");
    let id = listing.split("✓ ").nth(1).unwrap().split_whitespace().next().unwrap().to_string();
    assert!(w.desk.run(&["show", &id]).contains("hi from laptop"));

    w.laptop.run(&["run"]); // never runs twice
    assert_eq!(jsons(&w.laptop.queue().join("done/laptop")).len(), 1);
}

#[test]
fn alias_failure_retry_and_order() {
    let w = world("b");
    w.desk.run(&["add", "unit", "-t", "first", "--", "echo 1 >> log"]);
    w.desk.run(&["add", "unit", "-t", "broken", "--", "exit 3"]);
    w.desk.run(&["add", "laptop", "-t", "third", "--", "echo 3 >> log"]);
    let out = w.laptop.run(&["run"]);
    assert!(out.contains("failed (exit 3"), "{out}");
    assert_eq!(fs::read_to_string(w.laptop.root.join("log")).unwrap(), "1\n3\n");

    let broken = jsons(&w.laptop.queue().join("done")).into_iter().find(|j| j["title"] == "broken").unwrap();
    let id = broken["id"].as_str().unwrap();
    w.desk.run(&["retry", id]);
    assert!(w.desk.run(&["list", "unit"]).contains("broken"));
    w.laptop.run(&["run"]);
    let job: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(w.laptop.queue().join(format!("done/unit/{id}.json"))).unwrap()).unwrap();
    assert_eq!(job["history"].as_array().unwrap().len(), 1);
}

#[test]
fn cancel_and_stdin_script() {
    let w = world("c");
    w.desk.run_stdin(&["add", "laptop", "-t", "from stdin"], "touch made-by-stdin\n");
    w.desk.run(&["add", "laptop", "-t", "nope", "--", "touch should-not-exist"]);
    let nope = jsons(&w.desk.queue().join("pending/laptop")).into_iter().find(|j| j["title"] == "nope").unwrap();
    w.desk.run(&["cancel", nope["id"].as_str().unwrap()]);
    w.laptop.run(&["run"]);
    assert!(w.laptop.root.join("made-by-stdin").exists());
    assert!(!w.laptop.root.join("should-not-exist").exists());
}

#[test]
fn offline_queue_keeps_results_until_push() {
    let w = world("d");
    w.desk.run(&["add", "laptop", "--", "true"]);
    w.laptop.run(&["run", "-n"]); // dry run touches nothing
    assert_eq!(jsons(&w.laptop.queue().join("pending/laptop")).len(), 1);
    w.laptop.run(&["list"]); // pull while online
    let moved = w.bare.with_file_name("gone.git");
    fs::rename(&w.bare, &moved).unwrap(); // the queue host goes away
    assert!(w.laptop.run(&["run"]).contains("ok"));
    fs::rename(&moved, &w.bare).unwrap();
    w.laptop.run(&["run"]); // back online: the stored result goes out
    assert!(w.desk.run(&["list"]).contains('✓'));
}

#[test]
fn timeout_kills_the_job() {
    let w = world("e");
    w.desk.run(&["add", "laptop", "--timeout", "1", "-t", "slow", "--", "echo started; sleep 30"]);
    let out = w.laptop.run(&["run"]);
    assert!(out.contains("failed (exit 124"), "{out}");
    let job = jsons(&w.laptop.queue().join("done/laptop")).pop().unwrap();
    let output = job["result"]["output"].as_str().unwrap();
    assert!(output.starts_with("started") && output.ends_with("[whenup: timed out]"), "{output}");
}
