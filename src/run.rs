use crate::config::SuperworkConfig;
use crate::discover::{self, CrateInfo, Ecosystem};
use crate::graph;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};

/// Run an arbitrary command in every repo, ordered by dependency graph.
pub fn run_cmd(
    root: &Path,
    config: &SuperworkConfig,
    cmd: &str,
    filter: Option<&str>,
    changed_only: bool,
    jobs: usize,
    fail_fast: bool,
) -> Result<(), String> {
    let eco = discover::scan_ecosystem(root, config)?;
    let repos = select_repos(&eco, config, filter, changed_only, root)?;

    if repos.is_empty() {
        println!("no repos to process");
        return Ok(());
    }

    println!("running `{cmd}` in {} repos (jobs={})", repos.len(), jobs);
    println!();

    // Order repos by dependency level
    let ordered = order_repos_by_level(&eco, &repos)?;

    let mut failures = Vec::new();
    let mut successes = 0;

    for (level, level_repos) in ordered.iter().enumerate() {
        if level_repos.is_empty() {
            continue;
        }

        if jobs > 1 && level_repos.len() > 1 {
            // Parallel execution within level
            use std::sync::{Arc, Mutex, PoisonError};
            use std::thread;

            #[allow(clippy::type_complexity)]
            let results_vec: Arc<Mutex<Vec<(String, Result<CmdOutput, String>)>>> =
                Arc::new(Mutex::new(Vec::new()));

            for chunk in level_repos.chunks(jobs) {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|(repo_dir, repo_path)| {
                        let cmd = cmd.to_string();
                        let repo_dir = repo_dir.clone();
                        let repo_path = repo_path.clone();
                        let results_ref = Arc::clone(&results_vec);
                        thread::spawn(move || {
                            let result = run_shell_cmd(&cmd, &repo_path);
                            results_ref
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push((repo_dir, result));
                        })
                    })
                    .collect();
                for h in handles {
                    let _ = h.join();
                }
            }

            let batch = results_vec.lock().unwrap_or_else(PoisonError::into_inner);
            for (repo_dir, result) in batch.iter() {
                match result {
                    Ok(output) if output.success => {
                        println!("[L{level}] {repo_dir}: OK");
                        successes += 1;
                    }
                    Ok(output) => {
                        println!("[L{level}] {repo_dir}: FAIL (exit {})", output.code);
                        if !output.stderr_tail.is_empty() {
                            for line in output.stderr_tail.lines().take(5) {
                                println!("  {line}");
                            }
                        }
                        failures.push(repo_dir.clone());
                    }
                    Err(e) => {
                        println!("[L{level}] {repo_dir}: ERROR: {e}");
                        failures.push(repo_dir.clone());
                    }
                }
            }
            if fail_fast && !failures.is_empty() {
                return Err(format!("{} repos failed", failures.len()));
            }
        } else {
            // Sequential execution
            for (repo_dir, repo_path) in level_repos {
                print!("[L{level}] {repo_dir}: ");

                let result = run_shell_cmd(cmd, repo_path);

                match result {
                    Ok(output) => {
                        if output.success {
                            println!("OK");
                            successes += 1;
                        } else {
                            println!("FAIL (exit {})", output.code);
                            if !output.stderr_tail.is_empty() {
                                for line in output.stderr_tail.lines().take(10) {
                                    println!("  {line}");
                                }
                            }
                            failures.push(repo_dir.clone());
                            if fail_fast {
                                println!();
                                return Err(format!(
                                    "failed in {repo_dir} (exit {}). {successes} passed, 1 failed.",
                                    output.code
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        println!("ERROR: {e}");
                        failures.push(repo_dir.clone());
                        if fail_fast {
                            return Err(format!("error in {repo_dir}: {e}"));
                        }
                    }
                }
            }
        }
    }

    println!();
    println!("{successes} passed, {} failed", failures.len());

    if !failures.is_empty() {
        println!("failures:");
        for f in &failures {
            println!("  {f}");
        }
        Err(format!("{} repos failed", failures.len()))
    } else {
        Ok(())
    }
}

/// Run a named check from [checks] config, falling back to a default command.
pub fn run_check(
    root: &Path,
    config: &SuperworkConfig,
    check_name: &str,
    filter: Option<&str>,
    changed_only: bool,
    fail_fast: bool,
) -> Result<(), String> {
    let default_cmd = match check_name {
        "test" => "cargo test",
        "clippy" => "cargo clippy --all-targets -- -D warnings",
        "fmt" => "cargo fmt -- --check",
        "msrv" => "cargo hack check --rust-version",
        "semver" => "cargo semver-checks",
        _ => return Err(format!("unknown check: {check_name}")),
    };

    // Use config command if defined, otherwise use default
    let cmd = config
        .checks
        .commands
        .get(check_name)
        .map(|d| d.command().to_string())
        .unwrap_or_else(|| default_cmd.to_string());

    let eco = discover::scan_ecosystem(root, config)?;
    let repos = select_repos(&eco, config, filter, changed_only, root)?;

    if repos.is_empty() {
        println!("no repos to process for `{check_name}`");
        return Ok(());
    }

    println!(
        "running check `{check_name}` (`{cmd}`) in {} repos",
        repos.len()
    );
    println!();

    let ordered = order_repos_by_level(&eco, &repos)?;
    let mut failures = Vec::new();
    let mut successes = 0;

    for (level, level_repos) in ordered.iter().enumerate() {
        for (repo_dir, repo_path) in level_repos {
            // Allow per-repo command override
            let repo_cmd = config
                .check_command(check_name, repo_dir)
                .unwrap_or_else(|| cmd.clone());

            print!("[L{level}] {repo_dir}: ");

            match run_shell_cmd(&repo_cmd, repo_path) {
                Ok(output) if output.success => {
                    println!("OK");
                    successes += 1;
                }
                Ok(output) => {
                    println!("FAIL (exit {})", output.code);
                    if !output.stderr_tail.is_empty() {
                        for line in output.stderr_tail.lines().take(10) {
                            println!("  {line}");
                        }
                    }
                    failures.push(repo_dir.clone());
                    if fail_fast {
                        return Err(format!("{successes} passed, 1 failed in {repo_dir}"));
                    }
                }
                Err(e) => {
                    println!("ERROR: {e}");
                    failures.push(repo_dir.clone());
                    if fail_fast {
                        return Err(format!("error in {repo_dir}: {e}"));
                    }
                }
            }
        }
    }

    println!();
    println!("{successes} passed, {} failed", failures.len());
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("{} repos failed", failures.len()))
    }
}

/// Run cargo semver-checks on publishable crates that changed since last tag.
pub fn run_semver_check(
    root: &Path,
    config: &SuperworkConfig,
    filter: Option<&str>,
) -> Result<(), String> {
    let eco = discover::scan_ecosystem(root, config)?;
    let repos = select_repos(&eco, config, filter, true, root)?;

    // Filter to publishable crates only
    let publishable_repos: Vec<_> = repos
        .into_iter()
        .filter(|(_, crates)| crates.iter().any(|c| c.publishable))
        .collect();

    if publishable_repos.is_empty() {
        println!("no changed publishable crates to check");
        return Ok(());
    }

    println!(
        "running cargo semver-checks on {} repos",
        publishable_repos.len()
    );
    println!();

    let mut failures = Vec::new();
    let mut successes = 0;
    let mut skipped = 0;

    for (repo_dir, crates) in &publishable_repos {
        let repo_path = root.join(repo_dir);

        for ci in crates.iter().filter(|c| c.publishable) {
            let crate_dir = ci.manifest_path.parent().unwrap();
            print!("  {} ({}): ", ci.name, repo_dir);

            match run_shell_cmd("cargo semver-checks", crate_dir) {
                Ok(output) if output.success => {
                    println!("OK");
                    successes += 1;
                }
                Ok(output) if output.code == 1 => {
                    // semver-checks returns 1 for breaking changes
                    println!("BREAKING");
                    if !output.stderr_tail.is_empty() {
                        for line in output.stderr_tail.lines().take(5) {
                            println!("    {line}");
                        }
                    }
                    failures.push(ci.name.clone());
                }
                Ok(output) => {
                    // Other exit codes might mean "not published yet"
                    println!("skipped (exit {})", output.code);
                    skipped += 1;
                }
                Err(e) => {
                    println!("skipped ({e})");
                    skipped += 1;
                }
            }

            let _ = &repo_path;
        }
    }

    println!();
    println!(
        "{successes} OK, {} breaking, {skipped} skipped",
        failures.len()
    );
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("breaking changes in: {}", failures.join(", ")))
    }
}

/// Run cargo-copter to test reverse deps of a crate against local WIP.
pub fn run_copter(root: &Path, config: &SuperworkConfig, crate_name: &str) -> Result<(), String> {
    let eco = discover::scan_ecosystem(root, config)?;

    let target = eco
        .crates
        .get(crate_name)
        .ok_or_else(|| format!("crate '{crate_name}' not found"))?;

    let target_dir = target.manifest_path.parent().unwrap();

    // Find all reverse deps (crates that depend on this one)
    let reverse_deps: BTreeSet<&str> = eco
        .deps
        .iter()
        .filter(|d| d.to_crate == crate_name)
        .map(|d| d.from_crate.as_str())
        .collect();

    if reverse_deps.is_empty() {
        println!("{crate_name} has no internal reverse dependencies");
        return Ok(());
    }

    // Collect unique repo directories for reverse deps
    let mut dep_dirs: Vec<String> = Vec::new();
    for dep_name in &reverse_deps {
        if let Some(info) = eco.crates.get(*dep_name) {
            let dir = info
                .manifest_path
                .parent()
                .unwrap()
                .to_string_lossy()
                .to_string();
            if !dep_dirs.contains(&dir) {
                dep_dirs.push(dir);
            }
        }
    }

    println!(
        "testing {} reverse deps of {crate_name} via cargo-copter:",
        reverse_deps.len()
    );
    for name in &reverse_deps {
        println!("  {name}");
    }
    println!();

    // Build cargo-copter command
    let mut cmd_parts = vec![
        "cargo".to_string(),
        "copter".to_string(),
        "-p".to_string(),
        target_dir.to_string_lossy().to_string(),
        "--only-check".to_string(),
        "--simple".to_string(),
    ];

    for dir in &dep_dirs {
        cmd_parts.push("--dependent-paths".to_string());
        cmd_parts.push(dir.clone());
    }

    let cmd_str = cmd_parts.join(" ");
    println!("running: {cmd_str}");
    println!();

    let output = run_shell_cmd(&cmd_str, root)?;
    if !output.stdout_tail.is_empty() {
        println!("{}", output.stdout_tail);
    }
    if !output.stderr_tail.is_empty() {
        eprintln!("{}", output.stderr_tail);
    }

    if output.success {
        Ok(())
    } else {
        Err(format!("cargo-copter failed (exit {})", output.code))
    }
}

/// Run `cargo outdated` across all repos in parallel and aggregate results.
pub fn run_outdated(
    root: &Path,
    config: &SuperworkConfig,
    filter: Option<&str>,
    deep: bool,
) -> Result<(), String> {
    let eco = discover::scan_ecosystem(root, config)?;
    let repos = select_repos(&eco, config, filter, false, root)?;

    if repos.is_empty() {
        println!("no repos to check");
        return Ok(());
    }

    // Collect unique (repo_dir, repo_path) pairs
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut repo_paths: Vec<(String, std::path::PathBuf)> = Vec::new();
    for (repo_dir, crates) in &repos {
        if seen.insert(repo_dir.clone()) {
            let path = if let Some(first) = crates.first() {
                if let Some(ws) = &first.workspace_root {
                    ws.parent().unwrap_or(ws).to_path_buf()
                } else {
                    first.manifest_path.parent().unwrap().to_path_buf()
                }
            } else {
                root.join(repo_dir)
            };
            repo_paths.push((repo_dir.clone(), path));
        }
    }

    println!("checking {} repos for outdated deps...", repo_paths.len());

    // Run in parallel
    #[allow(clippy::type_complexity)]
    let results: Arc<Mutex<Vec<(String, Vec<String>)>>> = Arc::new(Mutex::new(Vec::new()));
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let chunk_size = 8;
    for chunk in repo_paths.chunks(chunk_size) {
        use std::thread;
        let handles: Vec<_> = chunk
            .iter()
            .map(|(repo_dir, path)| {
                let repo_dir = repo_dir.clone();
                let path = path.clone();
                let results = Arc::clone(&results);
                let errors = Arc::clone(&errors);
                thread::spawn(move || {
                    let mut args = vec!["outdated", "--workspace"];
                    if !deep {
                        args.extend(["--depth", "1"]);
                    }
                    let output = Command::new("cargo")
                        .args(&args)
                        .current_dir(&path)
                        .output();

                    match output {
                        Ok(out) => {
                            let stdout = String::from_utf8_lossy(&out.stdout);
                            // Parse lines: keep only actual dep lines (4+ whitespace-separated tokens
                            // where the 2nd token contains a dot — i.e. a version string).
                            // This filters out: headers (Name/----), workspace crate name lines,
                            // separator (====), and "All dependencies up to date" messages.
                            let outdated: Vec<String> = stdout
                                .lines()
                                .filter(|l| {
                                    let tokens: Vec<&str> = l.split_whitespace().collect();
                                    tokens.len() >= 4
                                        && tokens[1].contains('.')
                                        && tokens[1]
                                            .chars()
                                            .next()
                                            .is_some_and(|c| c.is_ascii_digit())
                                })
                                .map(|l| l.to_string())
                                .collect();
                            if !outdated.is_empty() {
                                results
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .push((repo_dir, outdated));
                            }
                        }
                        Err(e) => {
                            let error = format!("{repo_dir}: {e}");
                            errors
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(error);
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            let _ = h.join();
        }
    }

    let mut results = Arc::try_unwrap(results)
        .unwrap()
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let errors = Arc::try_unwrap(errors)
        .unwrap()
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);

    results.sort_by(|a, b| a.0.cmp(&b.0));

    println!();
    let total_outdated: usize = results.iter().map(|(_, deps)| deps.len()).sum();

    if results.is_empty() {
        println!("all deps up to date");
    } else {
        // Column widths
        let repo_w = results
            .iter()
            .map(|(r, _)| r.len())
            .max()
            .unwrap_or(10)
            .max(4)
            + 2;
        // Parse each line into columns for alignment
        println!(
            "{:<repo_w$}  {:<30} {:<15} {:<15} Kind",
            "Repo", "Name", "Current", "Latest"
        );
        println!("{}", "-".repeat(repo_w + 75));
        for (repo_dir, lines) in &results {
            for line in lines {
                let tokens: Vec<&str> = line.split_whitespace().collect();
                if tokens.len() >= 5 {
                    let (name, cur, latest, kind) = (tokens[0], tokens[1], tokens[3], tokens[4]);
                    println!(
                        "{:<repo_w$}  {:<30} {:<15} {:<15} {}",
                        repo_dir, name, cur, latest, kind
                    );
                } else {
                    println!("{:<repo_w$}  {}", repo_dir, line);
                }
            }
        }
        println!();
        println!(
            "{} outdated deps across {} repos",
            total_outdated,
            results.len()
        );
    }

    if !errors.is_empty() {
        println!();
        println!("errors:");
        for e in &errors {
            println!("  {e}");
        }
    }

    Ok(())
}

// ── Internal helpers ──

struct CmdOutput {
    success: bool,
    code: i32,
    stdout_tail: String,
    stderr_tail: String,
}

fn run_shell_cmd(cmd: &str, cwd: &Path) -> Result<CmdOutput, String> {
    let output = Command::new("sh")
        .args(["-c", cmd])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("executing `{cmd}`: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Keep last N lines for error reporting
    let stdout_tail: String = stdout
        .lines()
        .rev()
        .take(50)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let stderr_tail: String = stderr
        .lines()
        .rev()
        .take(50)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");

    Ok(CmdOutput {
        success: output.status.success(),
        code: output.status.code().unwrap_or(-1),
        stdout_tail,
        stderr_tail,
    })
}

/// Select repos to process, applying filters
fn select_repos<'a>(
    eco: &'a Ecosystem,
    _config: &SuperworkConfig,
    filter: Option<&str>,
    changed_only: bool,
    root: &Path,
) -> Result<Vec<(String, Vec<&'a CrateInfo>)>, String> {
    // Group crates by repo dir
    let mut by_repo: BTreeMap<String, Vec<&CrateInfo>> = BTreeMap::new();
    for info in eco.crates.values() {
        by_repo.entry(info.repo_dir.clone()).or_default().push(info);
    }

    let mut result: Vec<(String, Vec<&CrateInfo>)> = by_repo.into_iter().collect();

    // Apply crate name filter (glob-style)
    if let Some(pattern) = filter {
        result.retain(|(_, crates)| crates.iter().any(|c| glob_match(pattern, &c.name)));
    }

    // Filter to repos with changes since last tag
    if changed_only {
        result.retain(|(repo_dir, _)| {
            let repo_path = root.join(repo_dir);
            has_changes_since_last_tag(&repo_path)
        });
    }

    Ok(result)
}

/// Order repos by dependency level (leaves first)
fn order_repos_by_level(
    eco: &Ecosystem,
    repos: &[(String, Vec<&CrateInfo>)],
) -> Result<Vec<Vec<(String, std::path::PathBuf)>>, String> {
    let levels = graph::publish_order(eco, false)?;

    // Map crate names to their repo dirs
    let repo_set: BTreeSet<&str> = repos.iter().map(|(d, _)| d.as_str()).collect();

    // For each level, collect repo dirs that have crates at that level
    let mut result: Vec<Vec<(String, std::path::PathBuf)>> = Vec::new();
    let mut seen_repos: BTreeSet<String> = BTreeSet::new();

    for level in &levels {
        let mut level_repos: Vec<(String, std::path::PathBuf)> = Vec::new();
        for crate_name in level {
            if let Some(info) = eco.crates.get(crate_name) {
                if repo_set.contains(info.repo_dir.as_str()) && !seen_repos.contains(&info.repo_dir)
                {
                    let _repo_path = info
                        .manifest_path
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap_or(info.manifest_path.parent().unwrap());
                    // Use the repo root, not the crate subdir
                    let actual_repo_path = if let Some(ws_root) = &info.workspace_root {
                        ws_root.parent().unwrap().to_path_buf()
                    } else {
                        info.manifest_path.parent().unwrap().to_path_buf()
                    };
                    level_repos.push((info.repo_dir.clone(), actual_repo_path));
                    seen_repos.insert(info.repo_dir.clone());
                }
            }
        }
        if !level_repos.is_empty() {
            level_repos.sort_by(|a, b| a.0.cmp(&b.0));
            result.push(level_repos);
        }
    }

    // Add any repos not captured by levels (no internal deps)
    let mut remaining: Vec<(String, std::path::PathBuf)> = Vec::new();
    for (repo_dir, crates) in repos {
        if !seen_repos.contains(repo_dir) {
            if let Some(first) = crates.first() {
                let repo_path = if let Some(ws) = &first.workspace_root {
                    ws.parent().unwrap().to_path_buf()
                } else {
                    first.manifest_path.parent().unwrap().to_path_buf()
                };
                remaining.push((repo_dir.clone(), repo_path));
            }
        }
    }
    if !remaining.is_empty() {
        remaining.sort_by(|a, b| a.0.cmp(&b.0));
        result.push(remaining);
    }

    let _ = repo_set;
    Ok(result)
}

/// Check if a repo has commits since its last git tag
fn has_changes_since_last_tag(repo_path: &Path) -> bool {
    if !repo_path.exists() {
        return false;
    }

    // Get last tag
    let last_tag = Command::new("git")
        .args(["describe", "--tags", "--abbrev=0"])
        .current_dir(repo_path)
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        });

    match last_tag {
        Some(tag) => {
            // Check if there are commits since the tag
            let range = format!("{tag}..HEAD");
            Command::new("git")
                .args(["rev-list", "--count", &range])
                .current_dir(repo_path)
                .output()
                .ok()
                .and_then(|o| {
                    if o.status.success() {
                        String::from_utf8_lossy(&o.stdout)
                            .trim()
                            .parse::<usize>()
                            .ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0)
                > 0
        }
        None => {
            // No tags at all — consider everything changed
            true
        }
    }
}

/// Simple glob matching (supports * and ?)
fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') && !pattern.contains('?') {
        return pattern == text;
    }
    // Simple prefix/suffix glob
    if let Some(prefix) = pattern.strip_suffix('*') {
        return text.starts_with(prefix);
    }
    if let Some(suffix) = pattern.strip_prefix('*') {
        return text.ends_with(suffix);
    }
    // Contains glob: *middle*
    if pattern.starts_with('*') && pattern.ends_with('*') {
        let middle = &pattern[1..pattern.len() - 1];
        return text.contains(middle);
    }
    // Fallback: exact match
    pattern == text
}
