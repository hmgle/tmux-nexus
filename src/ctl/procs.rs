use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    process::Command,
};

use anyhow::{Context, Result};
use serde::Serialize;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    #[serde(skip)]
    pgid: i32,
    #[serde(skip)]
    tpgid: i32,
    pub comm: String,
    pub args: String,
}

#[derive(Clone, Debug, Default)]
pub struct ProcessTable {
    by_pid: HashMap<u32, ProcessInfo>,
    children_by_ppid: HashMap<u32, Vec<u32>>,
}

impl ProcessTable {
    pub fn snapshot() -> Result<Self> {
        let output = Command::new("ps")
            .args(["-eo", "pid=,ppid=,pgid=,tpgid=,comm=,args="])
            .output()
            .context("failed to run ps to inspect pane process trees")?;
        if !output.status.success() {
            anyhow::bail!(
                "ps failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Self::parse(&String::from_utf8_lossy(&output.stdout)))
    }

    pub fn parse(output: &str) -> Self {
        let mut by_pid = HashMap::new();
        let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
        for line in output.lines() {
            let Some(info) = parse_ps_line(line) else {
                continue;
            };
            children_by_ppid
                .entry(info.ppid)
                .or_default()
                .push(info.pid);
            by_pid.insert(info.pid, info);
        }
        Self {
            by_pid,
            children_by_ppid,
        }
    }

    /// Return the pane root process followed by its descendants in breadth-first order.
    pub fn subtree(&self, root_pid: u32) -> Vec<ProcessInfo> {
        let mut result = Vec::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(root_pid);
        visited.insert(root_pid);
        while let Some(pid) = queue.pop_front() {
            if let Some(info) = self.by_pid.get(&pid) {
                result.push(info.clone());
            }
            if let Some(children) = self.children_by_ppid.get(&pid) {
                for &child in children {
                    if visited.insert(child) {
                        queue.push_back(child);
                    }
                }
            }
        }
        result
    }

    /// Return descendant processes strictly below `root_pid`.
    pub fn descendants(&self, root_pid: u32) -> Vec<ProcessInfo> {
        let mut tree = self.subtree(root_pid);
        tree.retain(|proc| proc.pid != root_pid);
        tree
    }
}

fn parse_ps_line(line: &str) -> Option<ProcessInfo> {
    let trimmed = line.trim_start();
    let (pid_str, rest) = split_first_word(trimmed)?;
    let (ppid_str, rest) = split_first_word(rest)?;
    let (pgid, rest) = split_first_word(rest)?;
    let (tpgid, rest) = split_first_word(rest)?;
    let (comm, rest) = split_first_word(rest)?;
    let pid = pid_str.parse::<u32>().ok()?;
    let ppid = ppid_str.parse::<u32>().ok()?;
    let args = rest.trim().to_string();
    Some(ProcessInfo {
        pid,
        ppid,
        pgid: pgid.parse().ok()?,
        tpgid: tpgid.parse().ok()?,
        comm: comm.to_string(),
        args: if args.is_empty() {
            comm.to_string()
        } else {
            args
        },
    })
}

fn split_first_word(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => Some((&trimmed[..idx], trimmed[idx..].trim_start())),
        None => Some((trimmed, "")),
    }
}

/// Match a target command name against either the pane's foreground command
/// or a wrapper in its foreground process group (catching wrappers like `node .../codex`).
pub fn matches_command(
    pane_command: &str,
    subtree: &[ProcessInfo],
    expected: &[String],
    match_procs: bool,
) -> bool {
    if expected.is_empty() {
        return true;
    }
    if expected
        .iter()
        .any(|needle| pane_command.eq_ignore_ascii_case(needle))
    {
        return true;
    }
    if !match_procs {
        return false;
    }
    let Some(root) = subtree.first() else {
        return false;
    };
    // Descendants can include background jobs or processes on another TTY.
    root.tpgid > 0
        && subtree.iter().any(|proc| {
            proc.pgid == root.tpgid
                && proc.tpgid == root.tpgid
                && expected.iter().any(|needle| process_matches(proc, needle))
        })
}

fn process_matches(proc: &ProcessInfo, needle: &str) -> bool {
    if basename_matches(&proc.comm, needle) {
        return true;
    }
    // Only inspect the script position of an interpreter. An arbitrary
    // argument (e.g. "vim codex" or "sh -c agy") is not an executable.
    // Node can rename its main thread to MainThread, so use argv[0] to
    // identify the interpreter. Skip only known switches taking no value.
    let mut args = proc.args.split_whitespace();
    let Some(program) = args.next().and_then(|s| Path::new(s).file_name()?.to_str()) else {
        return false;
    };
    let python = program
        .strip_prefix("python")
        .is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    let node = matches!(program, "node" | "nodejs" | "bun");
    if !(python || node || matches!(program, "sh" | "bash" | "zsh")) {
        return false;
    }
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args
                .next()
                .is_some_and(|script| basename_matches(script, needle));
        }
        if (node
            && matches!(
                arg,
                "--no-warnings" | "--enable-source-maps" | "--trace-warnings"
            ))
            || (python && matches!(arg, "-u" | "-B" | "-E" | "-I" | "-O" | "-OO" | "-s" | "-S"))
        {
            continue;
        }
        return !arg.starts_with('-') && basename_matches(arg, needle);
    }
    false
}

fn basename_matches(token: &str, needle: &str) -> bool {
    let cleaned = token.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')'));
    if cleaned.eq_ignore_ascii_case(needle) {
        return true;
    }
    Path::new(cleaned)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::{matches_command, ProcessTable};

    #[test]
    fn ignores_background_jobs_other_terminals_and_argument_names() {
        let tree = ProcessTable::parse(
            "\
  100 1   100 101 sh    sh
  101 100 101 101 vim   vim /tmp/codex
  102 100 102 101 agy   agy
  103 101 103 103 codex codex
  104 101 101 101 sh    sh -c agy
",
        )
        .subtree(100);
        assert!(!matches_command(
            "vim",
            &tree,
            &["agy".into(), "codex".into()],
            true
        ));
    }

    #[test]
    fn recognizes_script_positions_without_matching_evaluated_code() {
        for (command, expected) in [
            ("MainThread /opt/node --no-warnings /tmp/codex", true),
            ("python3.14 /opt/python3.14 -u /tmp/codex", true),
            ("node node --eval codex", false),
            ("python3 python3 -u -m codex", false),
            ("sh sh -c codex", false),
        ] {
            let tree = ProcessTable::parse(&format!("100 1 100 100 {command}")).subtree(100);
            assert_eq!(
                matches_command("wrapper", &tree, &["codex".into()], true),
                expected,
                "{command}"
            );
        }
    }

    #[test]
    fn builds_subtree_and_matches_wrapped_agents() {
        let sample = "\
  100     1 100 101 zsh        -zsh
  101   100 101 101 node       node /home/user/.npm/bin/codex --no-alt-screen
  102   101 101 101 cargo      cargo test --locked
  200     1 200 200 bash       bash
";
        let table = ProcessTable::parse(sample);
        let tree = table.subtree(100);
        assert_eq!(tree.len(), 3);
        assert_eq!(table.descendants(100).len(), 2);

        assert!(!matches_command("node", &tree, &["codex".into()], false));
        assert!(matches_command("node", &tree, &["codex".into()], true));
        assert!(!matches_command("node", &tree, &["agy".into()], true));
    }
}
