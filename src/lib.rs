//! psmisc — /proc-based process utilities (pstree, killall matching,
//! fuser file→pid mapping, pidof) plus backend dispatch to the real
//! psmisc binaries.
#![forbid(unsafe_code)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}

// ---------- /proc model ----------

/// Minimal process record parsed from /proc.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    /// comm from /proc/pid/comm (may be truncated to 15 chars).
    pub comm: String,
    /// state char from stat (R/S/D/Z/T/I…).
    pub state: char,
    pub uid: u32,
}

/// Parse `/proc/<pid>/stat` — the comm field is inside parens and may
/// contain spaces/parens itself, so split after the last ')'.
fn parse_stat(stat: &str, comm_fallback: &str) -> Option<(u32, char)> {
    let close = stat.rfind(')')?;
    let rest = stat[close + 1..].trim_start();
    let mut it = rest.split_whitespace();
    let state = it.next()?.chars().next()?;
    // fields after state: ppid is field 4 overall → index 1 here
    let ppid: u32 = it.next()?.parse().ok()?;
    let _ = comm_fallback;
    Some((ppid, state))
}

/// Scan a proc root (`/proc` or test dir) for processes.
pub fn scan_proc(root: &Path) -> Vec<ProcInfo> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid_s) = name.to_str() else { continue };
        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        let comm = std::fs::read_to_string(p.join("comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| pid_s.to_string());
        let (ppid, state) = std::fs::read_to_string(p.join("stat"))
            .ok()
            .and_then(|s| parse_stat(&s, &comm))
            .unwrap_or((0, '?'));
        let uid = std::fs::read_to_string(p.join("status"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("Uid:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse().ok())
            })
            .unwrap_or(u32::MAX);
        out.push(ProcInfo {
            pid,
            ppid,
            comm,
            state,
            uid,
        });
    }
    out.sort_by_key(|p| p.pid);
    out
}

// ---------- pstree ----------

/// A node in the process tree.
#[derive(Debug, Clone)]
pub struct ProcNode {
    pub info: ProcInfo,
    pub children: Vec<ProcNode>,
}

/// Build a forest from a process list (ppid links). Orphans (ppid not
/// in set) attach to a synthetic root.
pub fn build_forest(procs: &[ProcInfo]) -> Vec<ProcNode> {
    let by_pid: BTreeMap<u32, &ProcInfo> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut children_of: BTreeMap<u32, Vec<&ProcInfo>> = BTreeMap::new();
    let mut roots = Vec::new();
    for p in procs {
        if p.ppid != 0 && by_pid.contains_key(&p.ppid) {
            children_of.entry(p.ppid).or_default().push(p);
        } else {
            roots.push(p);
        }
    }
    fn build(p: &ProcInfo, children_of: &BTreeMap<u32, Vec<&ProcInfo>>) -> ProcNode {
        let mut kids: Vec<ProcNode> = children_of
            .get(&p.pid)
            .map(|v| v.iter().map(|c| build(c, children_of)).collect())
            .unwrap_or_default();
        kids.sort_by_key(|k| k.info.pid);
        ProcNode {
            info: p.clone(),
            children: kids,
        }
    }
    let mut forest: Vec<ProcNode> = roots.iter().map(|r| build(r, &children_of)).collect();
    forest.sort_by_key(|n| n.info.pid);
    forest
}

/// Render pstree-style text: `name(pid)` with `├─`/`└─` branches.
pub fn render_pstree(forest: &[ProcNode]) -> String {
    let mut out = String::new();
    for (i, node) in forest.iter().enumerate() {
        let last = i == forest.len() - 1;
        render_node(node, "", last, true, &mut out);
    }
    out
}

fn render_node(n: &ProcNode, prefix: &str, last: bool, is_root: bool, out: &mut String) {
    if !is_root {
        out.push_str(prefix);
        out.push_str(if last { "└── " } else { "├── " });
    }
    out.push_str(&format!("{}({})\n", n.info.comm, n.info.pid));
    let child_prefix = if is_root {
        String::new()
    } else {
        format!("{}{}", prefix, if last { "    " } else { "│   " })
    };
    for (i, c) in n.children.iter().enumerate() {
        render_node(c, &child_prefix, i == n.children.len() - 1, false, out);
    }
}

// ---------- killall / pidof matching ----------

/// psmisc killall name matching: `name` matches comm exactly;
/// `-name` matches comms *starting with* name (prefix match, the
/// "kill all processes whose name begins with" form).
pub fn killall_match(pattern: &str, comm: &str) -> bool {
    if let Some(prefix) = pattern.strip_prefix('-') {
        !prefix.is_empty() && comm.starts_with(prefix)
    } else {
        comm == pattern
    }
}

/// pids whose comm matches any pattern (killall dry-run list).
pub fn killall_targets(procs: &[ProcInfo], patterns: &[String]) -> Vec<u32> {
    let mut out: Vec<u32> = procs
        .iter()
        .filter(|p| patterns.iter().any(|pat| killall_match(pat, &p.comm)))
        .map(|p| p.pid)
        .collect();
    out.sort_unstable();
    out
}

/// pgrep -x / pidof semantics: exact comm match → pids.
pub fn pgrep_exact(procs: &[ProcInfo], name: &str) -> Vec<u32> {
    let mut out: Vec<u32> = procs
        .iter()
        .filter(|p| p.comm == name)
        .map(|p| p.pid)
        .collect();
    out.sort_unstable();
    out
}

// ---------- fuser ----------

/// Find pids with `path` open — scans `<proc>/<pid>/fd/*` symlinks.
/// Returns (pid, fd_target) pairs sorted by pid.
pub fn fuser_pids(proc_root: &Path, path: &Path) -> Vec<(u32, String)> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return out;
    };
    for e in entries.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let fd_dir = e.path().join("fd");
        let Ok(fds) = std::fs::read_dir(&fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            // compare canonical paths; also match literal for deleted files
            let tcanon = target.canonicalize().unwrap_or_else(|_| target.clone());
            if tcanon == canonical || target == path {
                out.push((pid, target.to_string_lossy().to_string()));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn proc(pid: u32, ppid: u32, comm: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid,
            comm: comm.into(),
            state: 'S',
            uid: 0,
        }
    }

    #[test]
    fn stat_parsing_with_spaces_in_comm() {
        // comm "(my proc)" contains space+paren — split after LAST ')'
        let stat = "123 (my proc) S 1 123 123 0 -1 4194304 100 0 0 0 10 5 0 0 20 0 1 0 50 1000 1000 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0";
        let (ppid, state) = parse_stat(stat, "my proc").unwrap();
        assert_eq!(ppid, 1);
        assert_eq!(state, 'S');
    }

    #[test]
    fn forest_and_render() {
        let procs = vec![
            proc(1, 0, "init"),
            proc(2, 1, "systemd"),
            proc(3, 2, "sshd"),
            proc(4, 2, "bash"),
        ];
        let forest = build_forest(&procs);
        assert_eq!(forest.len(), 1);
        assert_eq!(forest[0].info.comm, "init");
        assert_eq!(forest[0].children[0].children.len(), 2);
        let text = render_pstree(&forest);
        assert!(text.contains("init(1)"));
        assert!(text.contains("sshd(3)"));
        assert!(text.contains("└──"));
    }

    #[test]
    fn killall_prefix_semantics() {
        assert!(killall_match("nginx", "nginx"));
        assert!(!killall_match("nginx", "nginx-worker"));
        assert!(killall_match("-nginx", "nginx-worker")); // prefix form
        assert!(killall_match("-ng", "nginx"));
        assert!(!killall_match("-", "anything"));
    }

    #[test]
    fn killall_targets_and_pgrep() {
        let procs = vec![
            proc(10, 1, "nginx"),
            proc(11, 1, "nginx-worker"),
            proc(12, 1, "sshd"),
        ];
        assert_eq!(killall_targets(&procs, &["nginx".into()]), vec![10]);
        assert_eq!(killall_targets(&procs, &["-nginx".into()]), vec![10, 11]);
        assert_eq!(pgrep_exact(&procs, "sshd"), vec![12]);
    }

    #[test]
    fn fuser_finds_open_files() {
        // build a fake proc tree: <root>/1234/fd/3 -> target file
        let dir = std::env::temp_dir().join(format!("fuser-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("data.bin");
        fs::write(&target, b"x").unwrap();
        let fd = dir.join("1234/fd");
        fs::create_dir_all(&fd).unwrap();
        std::os::unix::fs::symlink(&target, fd.join("3")).unwrap();
        let hits = fuser_pids(&dir, &target);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 1234);
        let _ = fs::remove_dir_all(&dir);
    }
}
