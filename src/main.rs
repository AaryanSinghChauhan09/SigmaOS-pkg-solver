//! CLI for sigmaos-pkg-solver.
//!
//! Reads a repository description (JSON: `{ "candidates": [...],
//! "installed": [...] }` of pkg-core `Package` records) and prints an
//! install/upgrade/keep plan for the requested roots.

use clap::{Parser, Subcommand};
use sigmaos_pkg_core::Package;
use sigmaos_pkg_solver::{Solver, Universe};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "sigmaos-pkg-solver", about = "SigmaOS dependency solver")]
struct Cli {
    /// Repository JSON file (pkg-core Package records).
    #[arg(long, global = true, default_value = "/var/lib/sigmaos/pkg/repo.json")]
    repo: PathBuf,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Compute an install plan for the given roots.
    Solve {
        /// Packages to install (names, optionally `name>=1.2`).
        roots: Vec<String>,
        /// Emit the plan as JSON.
        #[arg(long)]
        json: bool,
        /// Additionally hold these package names (repeatable).
        #[arg(long = "held")]
        held: Vec<String>,
    },
    /// Dry-run explanation: show which candidates each root could pick.
    Explain { root: String },
    /// Explain why a package is installed (reverse dependency).
    Why { package: String },
    /// List all installed packages.
    List,
    /// Show package details.
    Info { package: String },
    /// Search packages by name or description (like `pacman -Ss` / `apt-cache search`).
    Search {
        /// Search query (matches name or description).
        query: String,
        /// Only search installed packages.
        #[arg(long)]
        installed: bool,
        /// Only search repository candidates.
        #[arg(long)]
        repo: bool,
    },
    /// Add a package to the repository (reads JSON from stdin or file).
    Add {
        /// Read package JSON from stdin instead of file.
        #[arg(long)]
        stdin: bool,
        /// Package JSON file path.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Mark package as installed (add to installed list).
        #[arg(long)]
        installed: bool,
    },
    /// Remove a package from the repository (like `pacman -R`).
    Remove {
        /// Package name to remove.
        package: String,
        /// Also remove dependencies that are no longer needed (like `pacman -Rs`).
        #[arg(long, short)]
        recursive: bool,
        /// Only show what would be removed without actually removing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Check system consistency (like `pacman -Qk`).
    Check {
        /// Check specific package only.
        package: Option<String>,
        /// Check for missing dependencies.
        #[arg(long)]
        deps: bool,
        /// Check for file conflicts.
        #[arg(long)]
        files: bool,
    },
}

#[derive(serde::Deserialize, serde::Serialize)]
struct RepoFile {
    #[serde(default)]
    candidates: Vec<Package>,
    #[serde(default)]
    installed: Vec<Package>,
    #[serde(default)]
    held: Vec<String>,
}

fn load_repo(path: &PathBuf) -> Result<Universe, Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(path)?;
    let repo: RepoFile = serde_json::from_str(&text)?;
    let mut u = Universe::new(repo.candidates, repo.installed);
    u.held = repo.held;
    Ok(u)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::init();
    let cli = Cli::parse();
    let universe = load_repo(&cli.repo)?;
    match cli.command {
        Commands::Solve { roots, json, held } => {
            let mut universe = universe;
            for h in held {
                if !universe.held.contains(&h) {
                    universe.held.push(h);
                }
            }
            if roots.is_empty() {
                eprintln!("error: no roots given");
                std::process::exit(2);
            }
            let held_names = universe.held.clone();
            let solver = Solver::new(universe);
            match solver.solve(&roots) {
                Ok(sol) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "install": sol.install.iter().map(|e| format!("{}={}", e.name, e.version)).collect::<Vec<_>>(),
                                "upgrade": sol.upgrade.iter().map(|(n,o,nw)| format!("{}:{}->{}", n, o, nw)).collect::<Vec<_>>(),
                                "keep": sol.keep.iter().map(|e| format!("{}={}", e.name, e.version)).collect::<Vec<_>>(),
                                "held": held_names,
                            })
                        );
                    } else {
                        for e in &sol.install {
                            println!("install {} {}", e.name, e.version);
                        }
                        for (n, o, nw) in &sol.upgrade {
                            println!("upgrade {} {} -> {}", n, o, nw);
                        }
                        for e in &sol.keep {
                            if held_names.contains(&e.name) {
                                println!("keep    {} {} (held)", e.name, e.version);
                            } else {
                                println!("keep    {} {}", e.name, e.version);
                            }
                        }
                        println!("-- {} package(s) selected", sol.selected());
                    }
                }
                Err(e) => {
                    eprintln!("solver: {}", e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Explain { root } => {
            let held = universe.held.clone();
            let solver = Solver::new(universe);
            let (name, con) = sigmaos_pkg_core::parse_dep(&root);
            println!("root: {} (constraint: {:?})", name, con);
            if held.contains(&name) {
                println!("note: {} is held — upgrades are blocked", name);
            }
            for (n, v) in solver.candidates_for(&name) {
                println!("candidate: {} {}", n, v);
            }
            // Re-run solve to surface the error or plan.
            match solver.solve(&[root]) {
                Ok(sol) => println!("plan: {} selected", sol.selected()),
                Err(e) => println!("result: {}", e),
            }
        }
        Commands::Why { package } => {
            // Find which installed packages depend on or provide this package
            let mut found = false;
            for inst in &universe.installed {
                if inst.name == package {
                    println!("{} is installed (version {})", inst.name, inst.version);
                    found = true;
                }
                // Check if this installed package depends on the target
                for dep in &inst.depends {
                    let (dep_name, _) = sigmaos_pkg_core::parse_dep(dep);
                    if dep_name == package || inst.provides.contains(&package) {
                        println!("  {} depends on {}", inst.name, package);
                        found = true;
                    }
                }
                // Check if this installed package provides the target
                if inst.provides.contains(&package) {
                    println!("  {} provides {}", inst.name, package);
                    found = true;
                }
            }
            // Also check candidates that might explain it
            for cand in &universe.candidates {
                if cand.name == package {
                    println!(
                        "{} is available in repository (version {})",
                        cand.name, cand.version
                    );
                    found = true;
                }
            }
            if !found {
                println!("{} is not installed or available", package);
            }
        }
        Commands::List => {
            for inst in &universe.installed {
                println!("{} {}", inst.name, inst.version);
            }
            println!("-- {} package(s) installed", universe.installed.len());
        }
        Commands::Info { package } => {
            let mut found = false;
            // Check installed first
            for inst in &universe.installed {
                if inst.name == package {
                    println!("Name: {}", inst.name);
                    println!("Version: {}", inst.version);
                    println!("Arch: {}", inst.arch);
                    println!("Description: {}", inst.description);
                    println!("Installed: yes");
                    if !inst.depends.is_empty() {
                        println!("Depends: {}", inst.depends.join(", "));
                    }
                    if !inst.provides.is_empty() {
                        println!("Provides: {}", inst.provides.join(", "));
                    }
                    if !inst.conflicts.is_empty() {
                        println!("Conflicts: {}", inst.conflicts.join(", "));
                    }
                    found = true;
                    break;
                }
            }
            // Check candidates if not found in installed
            if !found {
                for cand in &universe.candidates {
                    if cand.name == package {
                        println!("Name: {}", cand.name);
                        println!("Version: {}", cand.version);
                        println!("Arch: {}", cand.arch);
                        println!("Description: {}", cand.description);
                        println!("Installed: no");
                        if !cand.depends.is_empty() {
                            println!("Depends: {}", cand.depends.join(", "));
                        }
                        if !cand.provides.is_empty() {
                            println!("Provides: {}", cand.provides.join(", "));
                        }
                        if !cand.conflicts.is_empty() {
                            println!("Conflicts: {}", cand.conflicts.join(", "));
                        }
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                println!("Package '{}' not found", package);
                std::process::exit(1);
            }
        }
        Commands::Search {
            query,
            installed,
            repo,
        } => {
            let query_lower = query.to_lowercase();
            let mut found = false;

            // Search installed packages
            if !repo && (installed || (!installed && !repo)) {
                for inst in &universe.installed {
                    if inst.name.to_lowercase().contains(&query_lower)
                        || inst.description.to_lowercase().contains(&query_lower)
                    {
                        println!("{} {} — {}", inst.name, inst.version, inst.description);
                        found = true;
                    }
                }
            }

            // Search repository candidates
            if !installed && (repo || (!installed && !repo)) {
                for cand in &universe.candidates {
                    if cand.name.to_lowercase().contains(&query_lower)
                        || cand.description.to_lowercase().contains(&query_lower)
                    {
                        println!("{} {} — {}", cand.name, cand.version, cand.description);
                        found = true;
                    }
                }
            }

            if !found {
                println!("No packages found matching '{}'", query);
            }
        }
        Commands::Add {
            stdin,
            file,
            installed,
        } => {
            // Read package JSON from stdin or file
            let json_text = if stdin {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else if let Some(path) = file {
                std::fs::read_to_string(path)?
            } else {
                eprintln!("error: must specify --stdin or --file");
                std::process::exit(2);
            };

            // Parse package JSON
            let pkg: Package = serde_json::from_str(&json_text)?;

            // Load existing repo file
            let repo_text = std::fs::read_to_string(&cli.repo)?;
            let mut repo_file: RepoFile = serde_json::from_str(&repo_text)?;

            // Add package to appropriate list
            let target = if installed { "installed" } else { "candidates" };
            if installed {
                // Check if already installed
                if !repo_file.installed.iter().any(|p| p.name == pkg.name) {
                    repo_file.installed.push(pkg);
                }
            } else {
                // Check if already in candidates
                if !repo_file.candidates.iter().any(|p| p.name == pkg.name) {
                    repo_file.candidates.push(pkg);
                }
            }

            // Write back to repo file
            let new_repo = serde_json::to_string_pretty(&repo_file)?;
            std::fs::write(&cli.repo, new_repo)?;

            println!("Added package to {}", target);
        }
        Commands::Remove {
            package,
            recursive,
            dry_run,
        } => {
            // Load existing repo file
            let repo_text = std::fs::read_to_string(&cli.repo)?;
            let mut repo_file: RepoFile = serde_json::from_str(&repo_text)?;

            // Find the package in installed list
            let pkg_pos = repo_file.installed.iter().position(|p| p.name == package);

            if pkg_pos.is_none() {
                eprintln!("error: package '{}' is not installed", package);
                std::process::exit(1);
            }

            // Check for reverse dependencies before removing
            let mut to_remove = vec![package.clone()];
            if recursive {
                // Find dependencies of the target package that are no longer needed
                // (like `pacman -Rs`: remove package + orphaned dependencies)
                let mut changed = true;
                while changed {
                    changed = false;
                    // For each package in to_remove, find its dependencies
                    for inst in &repo_file.installed {
                        if !to_remove.contains(&inst.name) {
                            continue;
                        }
                        for dep in &inst.depends {
                            let (dep_name, _) = sigmaos_pkg_core::parse_dep(dep);
                            // Check if this dependency is needed by any package NOT in to_remove
                            let needed_by_other = repo_file.installed.iter().any(|other| {
                                !to_remove.contains(&other.name)
                                    && other.depends.iter().any(|d| {
                                        let (d_name, _) = sigmaos_pkg_core::parse_dep(d);
                                        d_name == dep_name
                                    })
                            });
                            // Check if dependency is installed
                            let dep_installed =
                                repo_file.installed.iter().any(|p| p.name == dep_name);
                            if dep_installed && !needed_by_other && !to_remove.contains(&dep_name) {
                                to_remove.push(dep_name);
                                changed = true;
                            }
                        }
                    }
                }
            }

            // Check if any installed package depends on the ones we're removing
            let mut blockers = Vec::new();
            for inst in &repo_file.installed {
                if to_remove.contains(&inst.name) {
                    continue;
                }
                for dep in &inst.depends {
                    let (dep_name, _) = sigmaos_pkg_core::parse_dep(dep);
                    if to_remove.contains(&dep_name) {
                        blockers.push(format!("{} requires {}", inst.name, dep_name));
                    }
                }
            }

            if !blockers.is_empty() && !recursive {
                eprintln!(
                    "error: cannot remove {} - the following packages depend on it:",
                    package
                );
                for b in blockers {
                    eprintln!("  {}", b);
                }
                eprintln!("Use --recursive to remove dependencies too.");
                std::process::exit(1);
            }

            if dry_run {
                println!("Would remove {} package(s):", to_remove.len());
                for name in &to_remove {
                    println!("  {}", name);
                }
            } else {
                // Remove packages from installed list
                repo_file.installed.retain(|p| !to_remove.contains(&p.name));

                // Write back to repo file
                let new_repo = serde_json::to_string_pretty(&repo_file)?;
                std::fs::write(&cli.repo, new_repo)?;

                println!("Removed {} package(s):", to_remove.len());
                for name in &to_remove {
                    println!("  {}", name);
                }
            }
        }
        Commands::Check {
            package,
            deps,
            files,
        } => {
            let mut issues = Vec::new();

            // Determine which packages to check
            let packages_to_check: Vec<&Package> = if let Some(ref pkg_name) = package {
                universe
                    .installed
                    .iter()
                    .filter(|p| p.name == *pkg_name)
                    .collect()
            } else {
                universe.installed.iter().collect()
            };

            if let Some(ref pkg_name) = package {
                if packages_to_check.is_empty() {
                    eprintln!("error: package '{}' is not installed", pkg_name);
                    std::process::exit(1);
                }
            }

            // Check dependencies
            if deps || (!deps && !files) {
                for pkg in &packages_to_check {
                    for dep in &pkg.depends {
                        let (dep_name, constraint) = sigmaos_pkg_core::parse_dep(dep);
                        let satisfied = universe.installed.iter().any(|p| {
                            p.name == dep_name
                                && sigmaos_pkg_core::version_ok(&p.version, &constraint)
                        });
                        if !satisfied {
                            issues.push(format!(
                                "{}: missing dependency {}{}",
                                pkg.name,
                                dep_name,
                                constraint
                                    .map(|c| format!(" ({:?})", c))
                                    .unwrap_or_default()
                            ));
                        }
                    }
                }
            }

            // Check that files owned by packages exist on disk (like `pacman -Qk`).
            // Packages without file data are skipped.
            if files {
                for pkg in &packages_to_check {
                    if pkg.files.is_empty() {
                        continue;
                    }
                    for f in &pkg.files {
                        let path = std::path::Path::new(f);
                        // symlink_metadata does not follow links, so a dangling
                        // symlink owned by the package still counts as present.
                        match std::fs::symlink_metadata(path) {
                            Ok(_) => {}
                            Err(_) => issues.push(format!("{}: missing file {}", pkg.name, f)),
                        }
                    }
                }
            }

            if issues.is_empty() {
                println!("System is consistent.");
            } else {
                println!("Found {} issue(s):", issues.len());
                for issue in issues {
                    println!("  {}", issue);
                }
                std::process::exit(1);
            }
        }
    }
    Ok(())
}
