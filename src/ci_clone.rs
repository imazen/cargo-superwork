//! Clone dependency repos as siblings for CI builds.
//!
//! `ci-clone` clones ecosystem repos that the CWD project depends on.
//! `--add-paths` adds `path = "..."` keys to version-only deps so the
//! cloned source is used instead of crates.io.
//! `--recursive` expands transitively: each cloned repo's deps are also
//! cloned and pathed, until the full closure is resolved.

use crate::config::SuperworkConfig;
use crate::manifest;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn run(
    _ecosystem_root: &Path,
    config: &SuperworkConfig,
    add_paths: bool,
    recursive: bool,
    dry_run: bool,
) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot determine CWD: {e}"))?;
    let parent = cwd
        .parent()
        .ok_or_else(|| "CWD has no parent directory".to_string())?;

    // Build crate_name → (repo_dir_name, git_url) from patch_repos + repo overrides.
    let crate_to_repo = build_crate_repo_map(config);

    // Phase 0: delete deps and sections listed in inline CI config.
    let delete_deps = read_delete_list(&cwd);
    if !delete_deps.is_empty() && !dry_run {
        delete_deps_from_project(&cwd, &delete_deps)?;
        println!("  deleted deps: {}", delete_deps.join(", "));
    }
    let delete_secs = read_delete_sections(&cwd);
    if !delete_secs.is_empty() && !dry_run {
        delete_sections_from_project(&cwd, &delete_secs)?;
        println!("  deleted sections: {}", delete_secs.join(", "));
    }

    // Build exclusion set: crates already provided by existing path deps in CWD.
    // These shouldn't be cloned separately (avoids collisions).
    let existing_path_crates = crates_with_resolved_paths(&cwd);
    let mut excluded_dirs: BTreeSet<String> = existing_path_crates
        .iter()
        .filter_map(|name| crate_to_repo.get(name.as_str()).map(|(dir, _)| dir.clone()))
        .collect();

    // Phase 1: find which sibling dirs we need from the CWD project's deps.
    let mut needed_dirs: BTreeSet<String> = BTreeSet::new();
    let owned_orgs = config.owned_orgs();
    collect_needed_dirs(&cwd, &crate_to_repo, &owned_orgs, &mut needed_dirs)?;

    // Remove excluded dirs (provided by existing path deps)
    for dir in &excluded_dirs {
        needed_dirs.remove(dir);
    }

    // Phase 2: clone, then recurse.
    let label = if dry_run { "[dry-run] " } else { "" };
    let mut cloned = 0;
    let mut existed = 0;
    let mut pathed_files = 0;

    // Iterative expansion: clone → scan new repos → clone their deps → repeat.
    let mut processed_dirs: BTreeSet<String> = BTreeSet::new();
    // The CWD project's dir is already "processed" (we don't clone ourselves).
    if let Some(cwd_name) = cwd.file_name().and_then(|s| s.to_str()) {
        processed_dirs.insert(cwd_name.to_string());
    }

    loop {
        let dirs_to_process: Vec<String> =
            needed_dirs.difference(&processed_dirs).cloned().collect();

        if dirs_to_process.is_empty() {
            break;
        }

        for dir in &dirs_to_process {
            processed_dirs.insert(dir.clone());
            let target = parent.join(dir);

            if target.exists() {
                println!("{label}  exists: {dir}");
                existed += 1;
            } else {
                let url = find_repo_url(dir, config);
                let Some(url) = url else {
                    eprintln!("  warning: no git URL for '{dir}', skipping");
                    continue;
                };

                println!("{label}  clone:  {dir} ← {url}");

                if !dry_run {
                    let status = Command::new("git")
                        .args(["clone", "--depth", "1", &url, &target.to_string_lossy()])
                        .status()
                        .map_err(|e| format!("git clone {url}: {e}"))?;

                    if !status.success() {
                        eprintln!("  ERROR: git clone failed for {dir}");
                        continue;
                    }
                }
                cloned += 1;
            }

            // After cloning, check what crates this dir provides.
            // Exclude their default dirs from further cloning (avoids collisions).
            if target.exists() {
                let provided = crates_provided_by_repo(&target);
                for crate_name in &provided {
                    if let Some((other_dir, _)) = crate_to_repo.get(crate_name.as_str()) {
                        if other_dir != dir {
                            excluded_dirs.insert(other_dir.clone());
                            needed_dirs.remove(other_dir);
                        }
                    }
                }
            }

            // If --recursive, scan the cloned repo for its own deps and add to needed_dirs.
            if recursive && target.exists() {
                collect_needed_dirs(&target, &crate_to_repo, &owned_orgs, &mut needed_dirs)?;
                // Re-apply exclusions after each expansion
                for excl in &excluded_dirs {
                    needed_dirs.remove(excl);
                }
            }
        }
    }

    // Phase 3: add path overrides AFTER all repos are cloned.
    // This ensures all sibling dirs exist when computing paths.
    if add_paths && !dry_run {
        // Discover all available dirs — processed_dirs plus any pre-existing
        // sibling repos (like ones referenced by existing path deps in CWD).
        let mut available_dirs = processed_dirs.clone();
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry.path().join("Cargo.toml").exists() {
                    if let Some(name) = entry.file_name().to_str() {
                        available_dirs.insert(name.to_string());
                    }
                }
            }
        }

        // Add paths to the CWD project
        for dir in &available_dirs {
            let n = add_path_overrides(&cwd, dir, &crate_to_repo)?;
            pathed_files += n;
        }

        // Add paths within each available repo, pointing to other available siblings
        for dir in &available_dirs {
            let target = parent.join(dir);
            if target.exists() && target != cwd {
                let n = add_path_overrides_to_repo(&target, &crate_to_repo, &available_dirs)?;
                pathed_files += n;
            }
        }

        // Also wildcard ALL existing path dep versions (not just newly added).
        // Version mismatches between Cargo.toml and cloned repos cause errors
        // even with path deps — cargo still checks version compatibility.
        wildcard_all_path_dep_versions(&cwd)?;
        for dir in &available_dirs {
            let target = parent.join(dir);
            if target.exists() && target != cwd {
                wildcard_all_path_dep_versions(&target)?;
            }
        }

        println!("{label}  pathed {pathed_files} manifests");
    }

    println!(
        "{label}{cloned} cloned, {existed} existed ({} total repos)",
        processed_dirs.len() - 1 // subtract CWD itself
    );
    Ok(())
}

/// Build a map: crate_name → (sibling_dir_name, git_url).
/// The dir name comes from the repo URL's last segment, which is the
/// actual repo name (matching the directory it clones into).
fn build_crate_repo_map(config: &SuperworkConfig) -> BTreeMap<String, (String, String)> {
    let mut map = BTreeMap::new();

    // First pass: build URL → dir_name mapping from [[repo]] overrides
    let mut url_to_dir: BTreeMap<String, String> = BTreeMap::new();
    for r in &config.repo {
        if let Some(gh) = &r.github {
            let url = format!("https://github.com/{gh}");
            let dir = r.dir.strip_prefix("../").unwrap_or(&r.dir).to_string();
            url_to_dir.insert(url, dir);
        }
    }

    for (crate_name, url) in &config.ci.patch_repos {
        // Use [[repo]] override dir if available, otherwise derive from URL
        let dir = if let Some(d) = url_to_dir.get(url) {
            d.clone()
        } else {
            url.strip_prefix("https://github.com/")
                .and_then(|s| s.split('/').nth(1))
                .unwrap_or(crate_name)
                .to_string()
        };
        map.insert(crate_name.clone(), (dir, url.clone()));
    }
    map
}

/// Scan Cargo.toml files in `repo_dir` for internal deps and add their
/// sibling dirs to `needed_dirs`.
/// Crate names that are already provided and shouldn't be cloned:
/// - Existing intra-repo path deps whose target exists on disk
/// - Existing git deps (cargo fetches them directly)
fn crates_with_resolved_paths(repo_dir: &Path) -> BTreeSet<String> {
    let mut result = BTreeSet::new();
    let manifests = find_manifests(repo_dir);
    for mp in &manifests {
        let content = std::fs::read_to_string(mp).unwrap_or_default();
        let doc: toml::Value = match toml::from_str(&content) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let manifest_dir = mp.parent().unwrap();
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(deps) = doc.get(section).and_then(|d| d.as_table()) {
                for (name, val) in deps {
                    let Some(tbl) = val.as_table() else {
                        continue;
                    };
                    let actual = tbl.get("package").and_then(|p| p.as_str()).unwrap_or(name);

                    // Path dep whose target exists on disk (intra-repo)
                    if let Some(path) = tbl.get("path").and_then(|p| p.as_str()) {
                        let resolved = manifest_dir.join(path);
                        if resolved.exists() {
                            result.insert(actual.to_string());
                        }
                    }
                    // Git deps: NOT excluded — we rewrite them to paths
                }
            }
        }
    }
    result
}

/// Return the set of crate names provided by a repo directory.
fn crates_provided_by_repo(repo_dir: &Path) -> BTreeSet<String> {
    let mut result = BTreeSet::new();
    let manifests = find_manifests(repo_dir);
    for mp in &manifests {
        let content = std::fs::read_to_string(mp).unwrap_or_default();
        let doc: toml::Value = match toml::from_str(&content) {
            Ok(d) => d,
            Err(_) => continue,
        };
        if let Some(name) = doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
        {
            result.insert(name.to_string());
        }
    }
    result
}

fn collect_needed_dirs(
    repo_dir: &Path,
    crate_to_repo: &BTreeMap<String, (String, String)>,
    owned_orgs: &[&str],
    needed_dirs: &mut BTreeSet<String>,
) -> Result<(), String> {
    // Find all Cargo.toml files in this repo
    let manifests = find_manifests(repo_dir);

    for manifest_path in &manifests {
        let content = std::fs::read_to_string(manifest_path).unwrap_or_default();
        let doc: toml::Value = match toml::from_str(&content) {
            Ok(d) => d,
            Err(_) => continue,
        };

        // Scan [dependencies], [dev-dependencies], [build-dependencies]
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let Some(deps) = doc.get(section).and_then(|d| d.as_table()) else {
                continue;
            };
            for (dep_name, dep_value) in deps {
                let tbl = dep_value.as_table();
                let actual_name = tbl
                    .and_then(|t| t.get("package"))
                    .and_then(|p| p.as_str())
                    .unwrap_or(dep_name);

                // Git dep: clone the repo so we can rewrite to a path dep.
                // (Git deps don't compose well — fetched repos have their own
                // path deps that don't exist in CI.)
                if let Some(git_url) = tbl.and_then(|t| t.get("git")).and_then(|g| g.as_str()) {
                    if let Some(dir) = owned_git_dep_dir(git_url, owned_orgs) {
                        needed_dirs.insert(dir);
                    }
                    continue;
                }

                // If this dep has a path already, extract the sibling dir.
                // But only if the target doesn't already exist — if it does,
                // there's no need to clone (avoids collisions like zentiff).
                if let Some(path) = tbl.and_then(|t| t.get("path")).and_then(|p| p.as_str()) {
                    let manifest_dir = manifest_path.parent().unwrap();
                    let resolved = manifest_dir.join(path);
                    if !resolved.exists() {
                        if let Some(dir) = extract_sibling_dir(path) {
                            needed_dirs.insert(dir);
                        }
                    }
                }
                // If no path but the crate is in our ecosystem, we'll need its repo
                else if let Some((dir, _)) = crate_to_repo.get(actual_name) {
                    needed_dirs.insert(dir.clone());
                }
            }
        }

        // Also scan [workspace.dependencies]
        if let Some(ws_deps) = doc
            .get("workspace")
            .and_then(|w| w.as_table())
            .and_then(|w| w.get("dependencies"))
            .and_then(|d| d.as_table())
        {
            for (dep_name, dep_value) in ws_deps {
                let actual_name = dep_value
                    .as_table()
                    .and_then(|t| t.get("package"))
                    .and_then(|p| p.as_str())
                    .unwrap_or(dep_name);

                if let Some(path) = dep_value
                    .as_table()
                    .and_then(|t| t.get("path"))
                    .and_then(|p| p.as_str())
                {
                    let manifest_dir = manifest_path.parent().unwrap();
                    let resolved = manifest_dir.join(path);
                    if !resolved.exists() {
                        if let Some(dir) = extract_sibling_dir(path) {
                            needed_dirs.insert(dir);
                        }
                    }
                } else if let Some((dir, _)) = crate_to_repo.get(actual_name) {
                    needed_dirs.insert(dir.clone());
                }
            }
        }
    }

    Ok(())
}

/// Add `path = "../{dir}/..."` to deps in the CWD project that reference
/// crates from the given sibling dir.
/// All `(target_spec, section)` dep-section locations that exist in `raw_doc`.
/// `target_spec = None` represents the top-level `[dependencies]` etc.;
/// `Some(spec)` represents `[target.<spec>.dependencies]` etc.
fn dep_section_locations(raw_doc: &toml::Value) -> Vec<(Option<String>, &'static str)> {
    let mut out: Vec<(Option<String>, &'static str)> = Vec::new();
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if raw_doc.get(section).and_then(|s| s.as_table()).is_some() {
            out.push((None, section));
        }
    }
    if let Some(target) = raw_doc.get("target").and_then(|t| t.as_table()) {
        for (target_spec, target_table) in target.iter() {
            let Some(target_table) = target_table.as_table() else {
                continue;
            };
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if target_table
                    .get(section)
                    .and_then(|s| s.as_table())
                    .is_some()
                {
                    out.push((Some(target_spec.clone()), section));
                }
            }
        }
    }
    out
}

/// Look up a `[<section>]` or `[target.<spec>.<section>]` entry in the raw
/// (read-only) manifest TOML.
fn raw_dep_table<'a>(
    raw_doc: &'a toml::Value,
    target_spec: Option<&str>,
    section: &str,
) -> Option<&'a toml::map::Map<String, toml::Value>> {
    match target_spec {
        None => raw_doc.get(section).and_then(|s| s.as_table()),
        Some(spec) => raw_doc
            .get("target")
            .and_then(|t| t.as_table())
            .and_then(|t| t.get(spec))
            .and_then(|t| t.as_table())
            .and_then(|t| t.get(section))
            .and_then(|s| s.as_table()),
    }
}

/// Strip git-coordinate keys from a dep entry. Used after we know we'll be
/// adding a `path`. Walks `[<section>]` or `[target.<spec>.<section>]`
/// based on `target_spec`.
fn strip_git_keys_from_dep(
    doc: &mut toml_edit::DocumentMut,
    target_spec: Option<&str>,
    section: &str,
    dep_name: &str,
) {
    let deps_mut: Option<&mut dyn toml_edit::TableLike> = match target_spec {
        None => doc.get_mut(section).and_then(|s| s.as_table_like_mut()),
        Some(spec) => {
            let target = doc.get_mut("target").and_then(|t| t.as_table_like_mut());
            target
                .and_then(|t| t.get_mut(spec).and_then(|x| x.as_table_like_mut()))
                .and_then(|t| t.get_mut(section).and_then(|s| s.as_table_like_mut()))
        }
    };
    let Some(deps_mut) = deps_mut else {
        return;
    };
    let Some(dep) = deps_mut.get_mut(dep_name) else {
        return;
    };
    if let Some(t) = dep.as_inline_table_mut() {
        t.remove("git");
        t.remove("branch");
        t.remove("tag");
        t.remove("rev");
    } else if let Some(t) = dep.as_table_mut() {
        t.remove("git");
        t.remove("branch");
        t.remove("tag");
        t.remove("rev");
    }
}

/// Tag whether a dep name was rewritten in some section. Lets us produce a
/// hard error if `[dependencies] foo = path = "X"` is established but
/// `[target.cfg(...)].dev-dependencies] foo = "0.2"` (no path) is still
/// present elsewhere — cargo will reject this with "different source paths
/// depending on the build target". The caller iterates every section in
/// `dep_section_locations` so we surface mismatches consistently.
fn add_path_overrides(
    project_dir: &Path,
    sibling_dir: &str,
    crate_to_repo: &BTreeMap<String, (String, String)>,
) -> Result<usize, String> {
    let manifests = find_manifests(project_dir);
    let mut modified = 0;

    // Find which crates live in this sibling dir
    let crates_in_dir: Vec<&str> = crate_to_repo
        .iter()
        .filter(|(_, (dir, _))| dir == sibling_dir)
        .map(|(name, _)| name.as_str())
        .collect();

    for manifest_path in &manifests {
        // Read the raw TOML to check which deps already have paths
        let raw_content = std::fs::read_to_string(manifest_path).unwrap_or_default();
        let raw_doc: toml::Value =
            toml::from_str(&raw_content).unwrap_or(toml::Value::Table(Default::default()));

        let (_, mut doc) = manifest::read_manifest(manifest_path)?;
        let mut changes = 0;

        for (target_spec, section) in dep_section_locations(&raw_doc) {
            for crate_name in &crates_in_dir {
                let Some(deps) = raw_dep_table(&raw_doc, target_spec.as_deref(), section) else {
                    continue;
                };
                // Bare-string entries (`dep = "1.0"`) are version-only deps —
                // the primary rewrite target. Table entries get inspected for
                // workspace/path/git keys below.
                let Some(dep_value) = deps.get(*crate_name) else {
                    continue;
                };
                let dep_entry = dep_value.as_table();

                // Skip `dep.workspace = true` entries: cargo forbids `path` /
                // `version` on inherited deps. Their resolution point is the
                // root [workspace.dependencies] table, handled below.
                if dep_entry.is_some_and(|t| t.contains_key("workspace")) {
                    continue;
                }

                // Skip deps with existing intra-workspace path (resolves within repo).
                // Cross-repo paths (outside repo root) should be rewritten.
                if let Some(existing_path) = dep_entry
                    .and_then(|t| t.get("path"))
                    .and_then(|p| p.as_str())
                {
                    if is_intra_repo_path(manifest_path, existing_path, project_dir) {
                        continue;
                    }
                }

                // Has git: rewrite to path
                let has_git = dep_entry.is_some_and(|t| t.contains_key("git"));

                let path = compute_dep_path(
                    manifest_path,
                    project_dir,
                    sibling_dir,
                    crate_name,
                    crate_to_repo,
                );
                if let Some(path) = path {
                    if has_git {
                        strip_git_keys_from_dep(
                            &mut doc,
                            target_spec.as_deref(),
                            section,
                            crate_name,
                        );
                    }
                    let did = match target_spec.as_deref() {
                        None => {
                            if manifest::set_dep_path(&mut doc, section, crate_name, &path) {
                                manifest::clear_dep_version(&mut doc, section, crate_name);
                                true
                            } else {
                                false
                            }
                        }
                        Some(spec) => {
                            if manifest::set_target_dep_path(
                                &mut doc, spec, section, crate_name, &path,
                            ) {
                                manifest::clear_target_dep_version(
                                    &mut doc, spec, section, crate_name,
                                );
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if did {
                        changes += 1;
                    }
                }
            }
        }

        // Also handle [workspace.dependencies]: member crates reference these
        // via `dep.workspace = true`, so skipping them left the CI project
        // itself on crates.io versions while every sibling clone got path
        // overrides — split dependency graphs and E0277 trait mismatches
        // across the boundary (zenpipe#39).
        if let Some(ws_deps) = raw_doc
            .get("workspace")
            .and_then(|w| w.as_table())
            .and_then(|w| w.get("dependencies"))
            .and_then(|d| d.as_table())
        {
            for crate_name in &crates_in_dir {
                let Some(dep_value) = ws_deps.get(*crate_name) else {
                    continue;
                };
                // Skip entries whose existing path resolves within this repo.
                if let Some(existing_path) = dep_value.get("path").and_then(|p| p.as_str()) {
                    if is_intra_repo_path(manifest_path, existing_path, project_dir) {
                        continue;
                    }
                }
                let Some(path) = compute_dep_path(
                    manifest_path,
                    project_dir,
                    sibling_dir,
                    crate_name,
                    crate_to_repo,
                ) else {
                    continue;
                };
                if dep_value.get("git").is_some() {
                    manifest::strip_ws_dep_git_keys(&mut doc, crate_name);
                }
                if manifest::set_ws_dep_path(&mut doc, crate_name, &path) {
                    manifest::clear_ws_dep_version(&mut doc, crate_name);
                    changes += 1;
                }
            }
        }

        if changes > 0 {
            manifest::write_manifest(manifest_path, &doc, false)?;
            modified += 1;
        }
    }

    Ok(modified)
}

/// Add path overrides to a cloned repo's manifests, pointing to other cloned siblings.
fn add_path_overrides_to_repo(
    repo_dir: &Path,
    crate_to_repo: &BTreeMap<String, (String, String)>,
    available_dirs: &BTreeSet<String>,
) -> Result<usize, String> {
    let manifests = find_manifests(repo_dir);
    let mut modified = 0;

    for manifest_path in &manifests {
        let raw_content = std::fs::read_to_string(manifest_path).unwrap_or_default();
        let raw_doc: toml::Value =
            toml::from_str(&raw_content).unwrap_or(toml::Value::Table(Default::default()));

        let (_, mut doc) = manifest::read_manifest(manifest_path)?;
        let mut changes = 0;

        for (target_spec, section) in dep_section_locations(&raw_doc) {
            let Some(deps) = raw_dep_table(&raw_doc, target_spec.as_deref(), section) else {
                continue;
            };
            let dep_names: Vec<String> = deps.keys().map(|k| k.to_string()).collect();

            for dep_name in &dep_names {
                // Bare-string entries (`dep = "1.0"`) are version-only deps —
                // the primary rewrite target. Table entries get inspected for
                // workspace/path/git keys below.
                let Some(dep_value) = deps.get(dep_name) else {
                    continue;
                };
                let dep_entry = dep_value.as_table();

                // Skip `dep.workspace = true` entries: cargo forbids `path` /
                // `version` on inherited deps. Their resolution point is the
                // root [workspace.dependencies] table, handled below.
                if dep_entry.is_some_and(|t| t.contains_key("workspace")) {
                    continue;
                }

                // Skip deps with existing intra-workspace path (resolves within repo).
                // Cross-repo paths (outside repo root) should be rewritten.
                if let Some(existing_path) = dep_entry
                    .and_then(|t| t.get("path"))
                    .and_then(|p| p.as_str())
                {
                    if is_intra_repo_path(manifest_path, existing_path, repo_dir) {
                        continue;
                    }
                }

                // Has git key: rewrite to path if we have a sibling clone for it
                let has_git = dep_entry.is_some_and(|t| t.contains_key("git"));
                let actual_name = dep_entry
                    .and_then(|t| t.get("package"))
                    .and_then(|p| p.as_str())
                    .unwrap_or(dep_name);

                // Find the sibling dir from git URL or crate registry
                let target_dir = if has_git {
                    dep_entry
                        .and_then(|t| t.get("git"))
                        .and_then(|g| g.as_str())
                        .and_then(|url| {
                            url.strip_prefix("https://github.com/")
                                .and_then(|s| s.split('/').nth(1))
                                .map(|s| s.trim_end_matches(".git").to_string())
                        })
                } else {
                    crate_to_repo.get(actual_name).map(|(d, _)| d.clone())
                };

                let Some(dir) = target_dir else {
                    continue;
                };

                if !available_dirs.contains(&dir) {
                    continue;
                }

                let path =
                    compute_dep_path(manifest_path, repo_dir, &dir, actual_name, crate_to_repo);
                if let Some(path) = path {
                    if has_git {
                        strip_git_keys_from_dep(
                            &mut doc,
                            target_spec.as_deref(),
                            section,
                            dep_name,
                        );
                    }
                    let did = match target_spec.as_deref() {
                        None => {
                            if manifest::set_dep_path(&mut doc, section, dep_name, &path) {
                                manifest::clear_dep_version(&mut doc, section, dep_name);
                                true
                            } else {
                                false
                            }
                        }
                        Some(spec) => {
                            if manifest::set_target_dep_path(
                                &mut doc, spec, section, dep_name, &path,
                            ) {
                                manifest::clear_target_dep_version(
                                    &mut doc, spec, section, dep_name,
                                );
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if did {
                        changes += 1;
                    }
                }
            }
        }

        // Also handle [workspace.dependencies]
        if let Some(ws_deps) = raw_doc
            .get("workspace")
            .and_then(|w| w.as_table())
            .and_then(|w| w.get("dependencies"))
            .and_then(|d| d.as_table())
        {
            for (dep_name, dep_value) in ws_deps {
                let Some((dir, _)) = crate_to_repo.get(dep_name.as_str()) else {
                    continue;
                };
                if !available_dirs.contains(dir) {
                    continue;
                }
                // Skip entries whose existing path resolves within this repo.
                if let Some(existing_path) = dep_value.get("path").and_then(|p| p.as_str()) {
                    if is_intra_repo_path(manifest_path, existing_path, repo_dir) {
                        continue;
                    }
                }
                let Some(path) =
                    compute_dep_path(manifest_path, repo_dir, dir, dep_name, crate_to_repo)
                else {
                    continue;
                };
                if dep_value.get("git").is_some() {
                    manifest::strip_ws_dep_git_keys(&mut doc, dep_name);
                }
                if manifest::set_ws_dep_path(&mut doc, dep_name, &path) {
                    manifest::clear_ws_dep_version(&mut doc, dep_name);
                    changes += 1;
                }
            }
        }

        if changes > 0 {
            manifest::write_manifest(manifest_path, &doc, false)?;
            modified += 1;
        }
    }

    Ok(modified)
}

/// Compute the relative path from a manifest to a crate in a sibling dir.
/// For workspace repos, finds the actual crate directory by scanning
/// the workspace members for a matching [package].name.
fn compute_dep_path(
    manifest_path: &Path,
    repo_dir: &Path,
    sibling_dir: &str,
    crate_name: &str,
    _crate_to_repo: &BTreeMap<String, (String, String)>,
) -> Option<String> {
    let manifest_dir = manifest_path.parent()?;
    // The sibling is a sibling of the REPO root, not of the manifest dir.
    // (For workspace members, the manifest dir is a subdirectory of the repo root.)
    let repo_parent = repo_dir.parent()?;
    let sibling_path = repo_parent.join(sibling_dir);

    if !sibling_path.exists() {
        return None;
    }

    // Check if the root Cargo.toml IS the crate (not a virtual workspace)
    let root_toml = sibling_path.join("Cargo.toml");
    if root_toml.exists() {
        if let Ok(content) = std::fs::read_to_string(&root_toml) {
            if let Ok(doc) = toml::from_str::<toml::Value>(&content) {
                // Direct package match at root
                if doc
                    .get("package")
                    .and_then(|p| p.get("name"))
                    .and_then(|n| n.as_str())
                    == Some(crate_name)
                {
                    return Some(pathdiff(manifest_dir, &sibling_path));
                }

                // Workspace — search members for the crate
                if let Some(members) = doc
                    .get("workspace")
                    .and_then(|w| w.as_table())
                    .and_then(|w| w.get("members"))
                    .and_then(|m| m.as_array())
                {
                    for member in members {
                        if let Some(member_str) = member.as_str() {
                            // Handle globs
                            if member_str.contains('*') {
                                let prefix = member_str.split('*').next().unwrap_or("");
                                let glob_dir = sibling_path.join(prefix);
                                if let Ok(entries) = std::fs::read_dir(&glob_dir) {
                                    for entry in entries.flatten() {
                                        if let Some(p) = check_member_name(
                                            &entry.path(),
                                            crate_name,
                                            manifest_dir,
                                        ) {
                                            return Some(p);
                                        }
                                    }
                                }
                            } else {
                                let member_path = sibling_path.join(member_str);
                                if let Some(p) =
                                    check_member_name(&member_path, crate_name, manifest_dir)
                                {
                                    return Some(p);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // No matching crate found — don't add a wrong path
    None
}

/// Check if a workspace member directory contains a crate with the given name.
fn check_member_name(member_dir: &Path, crate_name: &str, from_dir: &Path) -> Option<String> {
    let toml_path = member_dir.join("Cargo.toml");
    let content = std::fs::read_to_string(&toml_path).ok()?;
    let doc: toml::Value = toml::from_str(&content).ok()?;
    let name = doc
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())?;
    if name == crate_name {
        Some(pathdiff(from_dir, member_dir))
    } else {
        None
    }
}

fn pathdiff(from: &Path, to: &Path) -> String {
    // Count how many levels up from `from` to common ancestor, then down to `to`
    let from = from.canonicalize().unwrap_or_else(|_| from.to_path_buf());
    let to = to.canonicalize().unwrap_or_else(|_| to.to_path_buf());

    let from_parts: Vec<_> = from.components().collect();
    let to_parts: Vec<_> = to.components().collect();

    let common = from_parts
        .iter()
        .zip(to_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();

    // Joined with `/`, not the OS separator: the result goes into a
    // Cargo.toml, which takes forward slashes on every platform (a PathBuf
    // gave `..\\enough` on Windows).
    let ups = from_parts.len() - common;
    let mut parts: Vec<String> = vec!["..".to_string(); ups];
    for part in &to_parts[common..] {
        parts.push(part.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Read the delete list from [package.metadata.superwork.ci] or [workspace.metadata.superwork.ci].
fn read_delete_list(project_dir: &Path) -> Vec<String> {
    read_metadata_array(project_dir, "delete")
}

/// Read the delete_sections list (e.g., to remove [patch.crates-io] in CI).
fn read_delete_sections(project_dir: &Path) -> Vec<String> {
    read_metadata_array(project_dir, "delete_sections")
}

fn read_metadata_array(project_dir: &Path, key: &str) -> Vec<String> {
    let root_toml = project_dir.join("Cargo.toml");
    let content = std::fs::read_to_string(&root_toml).unwrap_or_default();
    let doc: toml::Value = match toml::from_str(&content) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };

    for base in ["package", "workspace"] {
        if let Some(arr) = doc
            .get(base)
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("superwork"))
            .and_then(|s| s.get("ci"))
            .and_then(|c| c.get(key))
            .and_then(|d| d.as_array())
        {
            return arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
        }
    }

    Vec::new()
}

/// Delete sections (e.g., patch.crates-io) from project manifests.
fn delete_sections_from_project(
    project_dir: &Path,
    sections_to_delete: &[String],
) -> Result<(), String> {
    let manifests = find_manifests(project_dir);

    for manifest_path in &manifests {
        let (_, mut doc) = manifest::read_manifest(manifest_path)?;
        let mut changes = 0;

        for section in sections_to_delete {
            if manifest::delete_section(&mut doc, section) {
                changes += 1;
            }
        }

        if changes > 0 {
            manifest::write_manifest(manifest_path, &doc, false)?;
        }
    }

    Ok(())
}

/// Delete deps from all manifests in the project, including feature references.
fn delete_deps_from_project(project_dir: &Path, deps_to_delete: &[String]) -> Result<(), String> {
    let manifests = find_manifests(project_dir);

    for manifest_path in &manifests {
        let (_, mut doc) = manifest::read_manifest(manifest_path)?;
        let mut changes = 0;

        for dep_name in deps_to_delete {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if manifest::delete_dep(&mut doc, section, dep_name) {
                    changes += 1;
                }
            }
            changes += manifest::strip_dep_from_features(&mut doc, dep_name);
        }

        if changes > 0 {
            manifest::write_manifest(manifest_path, &doc, false)?;
        }
    }

    Ok(())
}

/// Drop the version requirement from every cross-repo path dep, so the
/// cloned sibling's version always matches. (`version = "*"` would not
/// match a sibling on a prerelease such as archmage `0.9.31-beta.1`.)
fn wildcard_all_path_dep_versions(repo_dir: &Path) -> Result<(), String> {
    let manifests = find_manifests(repo_dir);

    for manifest_path in &manifests {
        let raw = std::fs::read_to_string(manifest_path).unwrap_or_default();
        let raw_doc: toml::Value =
            toml::from_str(&raw).unwrap_or(toml::Value::Table(Default::default()));
        let (_, mut doc) = manifest::read_manifest(manifest_path)?;
        let mut changes = 0;

        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let Some(deps) = raw_doc.get(section).and_then(|d| d.as_table()) else {
                continue;
            };
            for (name, val) in deps {
                let dep_path = val
                    .as_table()
                    .and_then(|t| t.get("path"))
                    .and_then(|p| p.as_str());
                let has_version = val.as_table().and_then(|t| t.get("version")).is_some()
                    || val.as_str().is_some();
                // Only wildcard cross-repo path deps; preserve intra-workspace versions.
                let is_cross_repo =
                    dep_path.is_some_and(|p| !is_intra_repo_path(manifest_path, p, repo_dir));
                if is_cross_repo
                    && has_version
                    && manifest::clear_dep_version(&mut doc, section, name)
                {
                    changes += 1;
                }
            }
        }

        // Also handle [workspace.dependencies]
        if let Some(ws_deps) = raw_doc
            .get("workspace")
            .and_then(|w| w.as_table())
            .and_then(|w| w.get("dependencies"))
            .and_then(|d| d.as_table())
        {
            for (name, val) in ws_deps {
                let dep_path = val
                    .as_table()
                    .and_then(|t| t.get("path"))
                    .and_then(|p| p.as_str());
                let has_version = val.as_table().and_then(|t| t.get("version")).is_some();
                // Only wildcard cross-repo path deps; preserve intra-workspace versions.
                let is_cross_repo =
                    dep_path.is_some_and(|p| !is_intra_repo_path(manifest_path, p, repo_dir));
                if is_cross_repo && has_version && manifest::clear_ws_dep_version(&mut doc, name) {
                    changes += 1;
                }
            }
        }

        if changes > 0 {
            manifest::write_manifest(manifest_path, &doc, false)?;
        }
    }

    Ok(())
}

/// Find all Cargo.toml files in a repo (workspace root + members).
fn find_manifests(repo_dir: &Path) -> Vec<PathBuf> {
    let mut manifests = Vec::new();
    let root_toml = repo_dir.join("Cargo.toml");
    if !root_toml.exists() {
        return manifests;
    }
    manifests.push(root_toml.clone());

    // Check for workspace members
    if let Ok(content) = std::fs::read_to_string(&root_toml) {
        if let Ok(doc) = toml::from_str::<toml::Value>(&content) {
            if let Some(members) = doc
                .get("workspace")
                .and_then(|w| w.as_table())
                .and_then(|w| w.get("members"))
                .and_then(|m| m.as_array())
            {
                for member in members {
                    if let Some(member_str) = member.as_str() {
                        // Handle simple paths (not globs)
                        let member_toml = repo_dir.join(member_str).join("Cargo.toml");
                        if member_toml.exists() {
                            manifests.push(member_toml);
                        }
                        // Handle globs like "crates/*"
                        if member_str.contains('*') {
                            let prefix = member_str.split('*').next().unwrap_or("");
                            let glob_dir = repo_dir.join(prefix);
                            if let Ok(entries) = std::fs::read_dir(&glob_dir) {
                                for entry in entries.flatten() {
                                    let p = entry.path().join("Cargo.toml");
                                    if p.exists() {
                                        manifests.push(p);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    manifests
}

/// Check whether a path dependency resolves within the given repo root.
/// Returns true if the resolved path is inside repo_dir (intra-workspace),
/// false if it escapes (cross-repo) or cannot be resolved.
fn is_intra_repo_path(manifest_path: &Path, dep_path: &str, repo_dir: &Path) -> bool {
    let manifest_dir = match manifest_path.parent() {
        Some(d) => d,
        None => return false,
    };
    let resolved = manifest_dir.join(dep_path);
    // Try canonicalize first; fall back to lexical normalization if the target
    // doesn't exist on disk (e.g., the dep hasn't been cloned yet).
    let resolved = resolved
        .canonicalize()
        .unwrap_or_else(|_| normalize_path(&resolved));
    let repo_root = repo_dir
        .canonicalize()
        .unwrap_or_else(|_| normalize_path(repo_dir));
    resolved.starts_with(&repo_root)
}

/// Lexically normalize a path (resolve `.` and `..` without touching the filesystem).
fn normalize_path(path: &Path) -> PathBuf {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                if !parts.is_empty() {
                    parts.pop();
                }
            }
            std::path::Component::CurDir => {}
            other => parts.push(other),
        }
    }
    parts.iter().collect()
}

/// Extract the sibling directory name from a relative path.
fn extract_sibling_dir(path: &str) -> Option<String> {
    // Skip all leading `..` segments, then take the first real dir name.
    // "../zenresize" → "zenresize"
    // "../zenjpeg/zenjpeg" → "zenjpeg"
    // "../../imageflow/imageflow_core" → "imageflow"
    // "../../../enough/crates/enough" → "enough"
    let parts: Vec<&str> = path.split('/').collect();
    let first_real = parts
        .iter()
        .find(|p| **p != ".." && **p != "." && !p.is_empty())?;
    Some((*first_real).to_string())
}

/// Find the git URL for a sibling directory name.
/// The sibling directory to clone for a git dependency, when it is hosted
/// by one of the owned orgs. A git dependency elsewhere (an upstream repo a
/// crate benchmarks against, say) is left alone: cargo fetches it at its
/// pinned rev, and cloning it by name under the default org would ask for a
/// repo that does not exist (`image-rs/image-png` became `imazen/image-png`).
fn owned_git_dep_dir(git_url: &str, owned_orgs: &[&str]) -> Option<String> {
    let mut parts = git_url.strip_prefix("https://github.com/")?.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?.trim_end_matches(".git");
    owned_orgs
        .iter()
        .any(|org| org.eq_ignore_ascii_case(owner))
        .then(|| repo.to_string())
}

fn find_repo_url(dir: &str, config: &SuperworkConfig) -> Option<String> {
    // Check [[repo]] overrides
    for r in &config.repo {
        let r_dir = r.dir.strip_prefix("../").unwrap_or(&r.dir);
        if r_dir == dir {
            if r.no_remote {
                return None;
            }
            if let Some(gh) = &r.github {
                return Some(format!("https://github.com/{gh}"));
            }
        }
    }

    // Check patch_repos — find a URL whose repo name matches
    for url in config.ci.patch_repos.values() {
        let repo_name = url
            .strip_prefix("https://github.com/")
            .and_then(|s| s.split('/').nth(1));
        if repo_name == Some(dir) {
            return Some(url.clone());
        }
    }

    // Fallback: convention
    Some(format!(
        "https://github.com/{}/{}",
        config.meta().default_github_org,
        dir
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn repo_map(entries: &[(&str, &str)]) -> BTreeMap<String, (String, String)> {
        entries
            .iter()
            .map(|(name, dir)| {
                (
                    name.to_string(),
                    (dir.to_string(), format!("https://github.com/imazen/{dir}")),
                )
            })
            .collect()
    }

    /// zenpipe#39: `[workspace.dependencies]` entries in the CI project itself
    /// must get path overrides. Member crates consume them via
    /// `dep.workspace = true`; missing them splits the dependency graph
    /// between the crates.io version (project) and the sibling clone (every
    /// other repo), producing E0277 trait mismatches across the boundary.
    #[test]
    fn git_deps_outside_owned_orgs_are_not_cloned() {
        let owned = ["imazen", "lilith"];
        assert_eq!(
            owned_git_dep_dir("https://github.com/imazen/zenpng", &owned).as_deref(),
            Some("zenpng")
        );
        assert_eq!(
            owned_git_dep_dir("https://github.com/lilith/image-tiff.git", &owned).as_deref(),
            Some("image-tiff")
        );
        assert_eq!(
            owned_git_dep_dir("https://github.com/image-rs/image-png", &owned),
            None
        );
        assert_eq!(owned_git_dep_dir("https://gitlab.com/x/y", &owned), None);
    }

    #[test]
    fn add_paths_rewrites_cwd_workspace_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path();
        let project = parent.join("project");

        write(
            &project.join("Cargo.toml"),
            r#"[workspace]
members = ["member", "direct"]

[workspace.dependencies]
enough = { version = "0.4", default-features = false }
whereat = "0.1.5"
"#,
        );
        write(
            &project.join("member/Cargo.toml"),
            r#"[package]
name = "member-crate"
version = "0.1.0"

[dependencies]
enough.workspace = true
whereat.workspace = true
"#,
        );
        // Second member with direct (non-inherited) deps: a bare-string
        // version dep and an expanded table dep.
        write(
            &project.join("direct/Cargo.toml"),
            r#"[package]
name = "direct-crate"
version = "0.1.0"

[dependencies]
enough = "0.4"
whereat = { version = "0.1.4", default-features = false }
"#,
        );
        write(
            &parent.join("enough/Cargo.toml"),
            "[package]\nname = \"enough\"\nversion = \"0.4.4\"\n",
        );
        write(
            &parent.join("whereat/Cargo.toml"),
            "[package]\nname = \"whereat\"\nversion = \"0.1.5\"\n",
        );

        let map = repo_map(&[("enough", "enough"), ("whereat", "whereat")]);
        for dir in ["enough", "whereat"] {
            add_path_overrides(&project, dir, &map).unwrap();
        }

        let rewritten = std::fs::read_to_string(project.join("Cargo.toml")).unwrap();
        let doc: toml::Value = toml::from_str(&rewritten).unwrap();
        let ws_deps = doc["workspace"]["dependencies"].as_table().unwrap();

        let enough = ws_deps["enough"].as_table().unwrap();
        assert_eq!(
            enough.get("path").and_then(|p| p.as_str()),
            Some("../enough")
        );
        assert!(
            enough.get("version").is_none(),
            "path overrides carry no version requirement"
        );
        assert_eq!(
            enough.get("default-features").and_then(|d| d.as_bool()),
            Some(false),
            "unrelated keys preserved"
        );

        // Bare-string entries are converted to inline tables with a path.
        let whereat = ws_deps["whereat"].as_table().unwrap();
        assert_eq!(
            whereat.get("path").and_then(|p| p.as_str()),
            Some("../whereat")
        );

        // Member `dep.workspace = true` entries must never gain a `path` —
        // cargo rejects `workspace = true` combined with `path`.
        let member = std::fs::read_to_string(project.join("member/Cargo.toml")).unwrap();
        let member_doc: toml::Value = toml::from_str(&member).unwrap();
        for dep in ["enough", "whereat"] {
            let entry = member_doc["dependencies"][dep].as_table().unwrap();
            assert_eq!(
                entry.get("workspace").and_then(|w| w.as_bool()),
                Some(true),
                "{dep}: workspace=true preserved"
            );
            assert!(
                entry.get("path").is_none(),
                "{dep}: member entry must not gain a path: {member}"
            );
        }

        // Direct member deps DO get paths — including bare-string version
        // deps (`enough = "0.4"`), which a registry/path split would
        // otherwise leave on crates.io (zenpipe#39, zencodecs case).
        let direct = std::fs::read_to_string(project.join("direct/Cargo.toml")).unwrap();
        let direct_doc: toml::Value = toml::from_str(&direct).unwrap();
        for dep in ["enough", "whereat"] {
            let entry = direct_doc["dependencies"][dep].as_table().unwrap();
            assert_eq!(
                entry.get("path").and_then(|p| p.as_str()),
                Some(format!("../../{dep}").as_str()),
                "{dep}: direct member dep pathed: {direct}"
            );
            assert!(
                entry.get("version").is_none(),
                "{dep}: direct member dep has no version requirement: {direct}"
            );
        }
    }

    /// A sibling on a prerelease (archmage `0.9.31-beta.1`) still resolves:
    /// `version = "*"` rejected it and failed every zen repo's CI.
    #[test]
    fn prerelease_sibling_resolves_through_the_path_override() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path();
        let project = parent.join("proj");
        write(
            &project.join("Cargo.toml"),
            "[package]\nname = \"proj\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\narchmage = { version = \"0.9.30\", default-features = false }\n",
        );
        write(&project.join("src/lib.rs"), "");
        write(
            &parent.join("archmage/Cargo.toml"),
            "[package]\nname = \"archmage\"\nversion = \"0.9.31-beta.1\"\nedition = \"2021\"\n",
        );
        write(&parent.join("archmage/src/lib.rs"), "");
        let map = repo_map(&[("archmage", "archmage")]);
        add_path_overrides(&project, "archmage", &map).unwrap();
        let rewritten = std::fs::read_to_string(project.join("Cargo.toml")).unwrap();
        let doc: toml::Value = toml::from_str(&rewritten).unwrap();
        let dep = doc["dependencies"]["archmage"].as_table().unwrap();
        assert_eq!(
            dep.get("path").and_then(|p| p.as_str()),
            Some("../archmage")
        );
        assert!(dep.get("version").is_none(), "{rewritten}");
        let out = std::process::Command::new(env!("CARGO"))
            .args(["generate-lockfile", "--offline"])
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cargo resolves the prerelease sibling: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Intra-workspace path entries (crates within the same repo) are left
    /// alone — only crates.io / cross-repo deps get sibling paths.
    #[test]
    fn add_paths_skips_intra_repo_workspace_deps() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path();
        let project = parent.join("project");

        write(
            &project.join("Cargo.toml"),
            r#"[workspace]
members = ["inner"]

[workspace.dependencies]
inner-crate = { version = "0.1.0", path = "inner" }
"#,
        );
        write(
            &project.join("inner/Cargo.toml"),
            "[package]\nname = \"inner-crate\"\nversion = \"0.1.0\"\n",
        );
        write(
            &parent.join("inner-crate/Cargo.toml"),
            "[package]\nname = \"inner-crate\"\nversion = \"0.1.0\"\n",
        );

        let map = repo_map(&[("inner-crate", "inner-crate")]);
        add_path_overrides(&project, "inner-crate", &map).unwrap();

        let rewritten = std::fs::read_to_string(project.join("Cargo.toml")).unwrap();
        let doc: toml::Value = toml::from_str(&rewritten).unwrap();
        let entry = doc["workspace"]["dependencies"]["inner-crate"]
            .as_table()
            .unwrap();
        assert_eq!(
            entry.get("path").and_then(|p| p.as_str()),
            Some("inner"),
            "intra-repo path preserved"
        );
        assert_eq!(
            entry.get("version").and_then(|v| v.as_str()),
            Some("0.1.0"),
            "intra-repo version preserved"
        );
    }
}
