use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

const LINUX_CARGO_TARGET: &str = "x86_64-unknown-linux-gnu";
const LINUX_ZIG_TARGET: &str = "x86_64-linux-gnu";

/// Files that carry the Axiom version outside Cargo.toml.
const VERSION_TARGET_FILES: &[(&str, &str)] = &[
    (
        "crates/core/src/config/schema.rs",
        "Core configuration default server version",
    ),
    ("ui/package.json", "Vite Web UI package manifest"),
    ("ui/package-lock.json", "Vite Web UI package-lock"),
    (
        "ui/src/pages/Settings.tsx",
        "Settings page UI fallback version",
    ),
    ("install.ps1", "PowerShell installation script LatestTag"),
    ("install.sh", "POSIX shell installation script LATEST_TAG"),
    ("README.md", "Root documentation, badges, and binary links"),
    ("docs/api.md", "API documentation version badge"),
    ("docs/building.md", "Build documentation version badge"),
    (
        "docs/configuration.md",
        "Configuration documentation and container tags",
    ),
];

fn repo_root() -> PathBuf {
    // xtask lives at <repo>/xtask
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("resolve repo root")
        .to_path_buf()
}

fn run_cmd(
    program: &str,
    args: &[&str],
    cwd: &Path,
    envs: &[(&str, String)],
) -> Result<(), String> {
    println!("==> ({}) {} {}", cwd.display(), program, args.join(" "));
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run `{program}`: {e}"))?;
    if !status.success() {
        return Err(format!(
            "`{program} {}` exited with status {}",
            args.join(" "),
            status.code().unwrap_or(1)
        ));
    }
    Ok(())
}

fn npm_program() -> &'static str {
    if cfg!(windows) {
        "npm.cmd"
    } else {
        "npm"
    }
}

fn ensure_zig_linux_wrappers(root: &Path) -> Result<Vec<(&'static str, String)>, String> {
    let wrap_dir = root.join("target").join("zig-wrappers");
    fs::create_dir_all(&wrap_dir)
        .map_err(|e| format!("failed to create {}: {e}", wrap_dir.display()))?;

    let self_exe = env::current_exe()
        .map_err(|e| format!("failed to locate xtask exe: {e}"))?
        .to_string_lossy()
        .into_owned();

    let (cc_path, ar_path) = if cfg!(windows) {
        let cc = wrap_dir.join("zig-cc-linux.cmd");
        let ar = wrap_dir.join("zig-ar-linux.cmd");
        fs::write(&cc, format!("@\"{self_exe}\" zig-cc %*\r\n"))
            .map_err(|e| format!("failed to write {}: {e}", cc.display()))?;
        fs::write(&ar, "@zig ar %*\r\n")
            .map_err(|e| format!("failed to write {}: {e}", ar.display()))?;
        (cc, ar)
    } else {
        let cc = wrap_dir.join("zig-cc-linux.sh");
        let ar = wrap_dir.join("zig-ar-linux.sh");
        fs::write(
            &cc,
            format!("#!/usr/bin/env sh\nexec \"{self_exe}\" zig-cc \"$@\"\n"),
        )
        .map_err(|e| format!("failed to write {}: {e}", cc.display()))?;
        fs::write(&ar, "#!/usr/bin/env sh\nexec zig ar \"$@\"\n")
            .map_err(|e| format!("failed to write {}: {e}", ar.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cc, fs::Permissions::from_mode(0o755));
            let _ = fs::set_permissions(&ar, fs::Permissions::from_mode(0o755));
        }
        (cc, ar)
    };

    let cc_str = cc_path.to_string_lossy().into_owned();
    let ar_str = ar_path.to_string_lossy().into_owned();

    Ok(vec![
        (
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            cc_str.clone(),
        ),
        ("CC_x86_64_unknown_linux_gnu", cc_str),
        ("AR_x86_64_unknown_linux_gnu", ar_str),
    ])
}

fn build_target(target: &str, release: bool, linux: bool) -> Result<(), String> {
    let root = repo_root();
    let ui = root.join("ui");

    let mut cargo_args = vec!["build"];
    if release {
        cargo_args.push("--release");
    }
    let envs = if linux {
        cargo_args.extend(["--target", LINUX_CARGO_TARGET]);
        ensure_zig_linux_wrappers(&root)?
    } else {
        Vec::new()
    };

    let build_ui = || -> Result<(), String> {
        let script = if release { "build:release" } else { "build" };
        run_cmd(npm_program(), &["run", script], &ui, &[])
    };

    let build_package = |package: &str| -> Result<(), String> {
        let mut args = cargo_args.clone();
        args.extend(["-p", package]);
        run_cmd("cargo", &args, &root, &envs)
    };

    match target {
        "ui" => build_ui(),
        "frontend" => build_package("axiom-frontend"),
        "backend" => build_package("axiom-backend"),
        "server" => build_package("axiom"),
        "all" => {
            build_ui()?;
            build_package("axiom-frontend")?;
            build_package("axiom-backend")?;
            build_package("axiom")
        }
        other => Err(format!(
            "unknown build target `{other}` (expected: all | ui | frontend | backend | server)"
        )),
    }
}

fn parse_semver(v: &str) -> Result<(u64, u64, u64), String> {
    let clean = v.trim();
    let clean = clean
        .strip_prefix('v')
        .or_else(|| clean.strip_prefix('V'))
        .unwrap_or(clean);
    let parts: Vec<&str> = clean.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(format!(
            "invalid semver `{v}` (expected e.g. 0.2.0 or 1.0.0)"
        ));
    }
    let major = parts[0]
        .parse::<u64>()
        .map_err(|_| format!("invalid major version in `{v}`"))?;
    let minor = parts[1]
        .parse::<u64>()
        .map_err(|_| format!("invalid minor version in `{v}`"))?;
    let patch = parts[2]
        .parse::<u64>()
        .map_err(|_| format!("invalid patch version in `{v}`"))?;
    Ok((major, minor, patch))
}

fn bump_semver(current: &str, target: &str) -> Result<String, String> {
    let (major, minor, patch) = parse_semver(current)?;
    let next = match target {
        "patch" => (major, minor, patch + 1),
        "minor" => (major, minor + 1, 0),
        "major" => (major + 1, 0, 0),
        other => {
            return Err(format!(
                "unknown bump target `{other}` (expected: patch | minor | major)"
            ))
        }
    };
    Ok(format!("{}.{}.{}", next.0, next.1, next.2))
}

fn replace_toml_workspace_version(content: &str, new_ver: &str) -> Result<String, String> {
    let mut in_ws_pkg = false;
    let mut updated = false;
    let mut out = String::with_capacity(content.len());

    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_ws_pkg = trimmed == "[workspace.package]";
        } else if in_ws_pkg && !updated && trimmed.starts_with("version") && trimmed.contains('=') {
            let line_ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            out.push_str(&format!("version = \"{new_ver}\"{line_ending}"));
            updated = true;
            continue;
        }
        out.push_str(line);
    }

    if !updated {
        return Err("could not find `version = ...` under [workspace.package]".to_string());
    }
    Ok(out)
}

fn extract_current_version(cargo_toml_content: &str) -> Option<String> {
    let ws_pos = cargo_toml_content.find("[workspace.package]")?;
    let slice = &cargo_toml_content[ws_pos..];
    let ver_key = "version = \"";
    let key_pos = slice.find(ver_key)?;
    let start = key_pos + ver_key.len();
    let rest = &slice[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn update_version(new_ver: &str, dry_run: bool, no_cargo: bool) -> Result<(), String> {
    let clean = new_ver.trim();
    let clean = clean
        .strip_prefix('v')
        .or_else(|| clean.strip_prefix('V'))
        .unwrap_or(clean);
    parse_semver(clean)?;

    let root = repo_root();
    let cargo_toml_path = root.join("Cargo.toml");
    let cargo_raw = fs::read_to_string(&cargo_toml_path)
        .map_err(|e| format!("failed to read {}: {e}", cargo_toml_path.display()))?;
    let current = extract_current_version(&cargo_raw)
        .ok_or_else(|| "could not locate [workspace.package] version in Cargo.toml".to_string())?;

    if current == clean {
        println!("Version is already {clean}. Nothing to update.");
        return Ok(());
    }

    let mode = if dry_run {
        "DRY RUN (no files will be written)"
    } else {
        "UPDATE"
    };
    println!("Axiom version update [{mode}]: {current} -> {clean}");

    let cargo_next = replace_toml_workspace_version(&cargo_raw, clean)?;
    if dry_run {
        println!("Would update Cargo.toml ({current} -> {clean})");
    } else {
        fs::write(&cargo_toml_path, cargo_next)
            .map_err(|e| format!("failed to write {}: {e}", cargo_toml_path.display()))?;
        println!("Updated Cargo.toml ({current} -> {clean})");
    }

    for (rel, description) in VERSION_TARGET_FILES {
        let path = root.join(rel);
        if !path.exists() {
            println!("Skipped {rel} ({description}): file not found");
            continue;
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let count = raw.matches(current.as_str()).count();
        if count == 0 {
            println!("Skipped {rel} ({description}): no old version found");
            continue;
        }
        if dry_run {
            println!("Would update {rel} ({count} replacement(s), {description})");
            continue;
        }
        let next = raw.replace(current.as_str(), clean);
        fs::write(&path, next).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        println!("Updated {rel} ({count} replacement(s), {description})");
    }

    if dry_run {
        println!("Dry run complete. No files were written.");
    } else {
        if !no_cargo {
            println!("==> Synchronizing Cargo.lock via cargo check...");
            run_cmd("cargo", &["check", "--workspace", "--quiet"], &root, &[])?;
        }
        println!("Version updated: {current} -> {clean}");
    }
    Ok(())
}

fn current_version() -> Result<String, String> {
    let root = repo_root();
    let cargo_path = root.join("Cargo.toml");
    let raw = fs::read_to_string(&cargo_path)
        .map_err(|e| format!("failed to read {}: {e}", cargo_path.display()))?;
    extract_current_version(&raw)
        .ok_or_else(|| "could not locate [workspace.package] version in Cargo.toml".to_string())
}

fn run_version_command(args: &[String]) -> Result<(), String> {
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let no_cargo = args.iter().any(|a| a == "--no-cargo");
    let words: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(|a| a.as_str())
        .collect();

    let current = current_version()?;
    match words.first().copied() {
        None | Some("get") => {
            println!("Axiom current version: {current}");
            Ok(())
        }
        Some("bump") => {
            let target = words.get(1).copied().unwrap_or("patch");
            let next = bump_semver(&current, target)?;
            update_version(&next, dry_run, no_cargo)
        }
        Some("set") => {
            let ver = words.get(1).ok_or_else(|| {
                "missing version argument (example: cargo xtask version set 0.2.0)".to_string()
            })?;
            update_version(ver, dry_run, no_cargo)
        }
        Some(ver) => update_version(ver, dry_run, no_cargo),
    }
}

fn print_help() {
    println!(
        "Axiom xtask

USAGE:
  cargo xtask build [all|ui|frontend|backend|server] [--release] [--linux]
  cargo xtask test
  cargo xtask version [get|set <version>|bump [patch|minor|major]|<version>] [--dry-run] [--no-cargo]

COMMANDS:
  build     Build Web UI, frontend DLL (axiom-frontend), backend DLL (axiom-backend), and launcher (axiom)
  test      Run the workspace test suite
  version   Show or update the workspace version across all target files

FLAGS:
  --release   Build with release optimizations
  --linux     Cross-compile for Linux amd64 (x86_64-unknown-linux-gnu) via Zig
  --dry-run   Preview version update without writing files
  --no-cargo  Skip `cargo check` after a version update

EXAMPLES:
  cargo xtask build all --release
  cargo xtask build frontend --release
  cargo xtask build backend --linux --release
  cargo xtask version
  cargo xtask version bump patch --dry-run
  cargo xtask version set 0.2.0"
    );
}

fn run_zig_cc(raw_args: &[String]) -> Result<(), String> {
    let mut forwarded: Vec<String> = vec!["cc".into(), "-target".into(), LINUX_ZIG_TARGET.into()];
    let mut skip_next = false;
    for arg in raw_args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "-target" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--target=") || arg.starts_with("-Wl,-O") {
            continue;
        }
        if let Some(resp_path) = arg.strip_prefix('@') {
            if let Ok(content) = fs::read_to_string(resp_path) {
                let filtered_lines: Vec<&str> = content
                    .lines()
                    .filter(|l| !l.trim().trim_matches('"').starts_with("-Wl,-O"))
                    .collect();
                let _ = fs::write(resp_path, filtered_lines.join("\n"));
            }
        }
        forwarded.push(arg.clone());
    }
    let status = Command::new("zig")
        .args(&forwarded)
        .status()
        .map_err(|e| format!("failed to run `zig`: {e}"))?;
    if !status.success() {
        return Err(format!(
            "`zig cc` exited with status {}",
            status.code().unwrap_or(1)
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return ExitCode::SUCCESS;
    }

    let res = match args[0].as_str() {
        "zig-cc" => run_zig_cc(&args[1..]),
        "build" => {
            let mut target = "all";
            let mut release = false;
            let mut linux = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--release" => release = true,
                    "--linux" | "--amd64" => linux = true,
                    other => target = other,
                }
            }
            build_target(target, release, linux)
        }
        "test" => {
            let root = repo_root();
            run_cmd(
                "cargo",
                &["test", "--workspace", "--", "--test-threads=1"],
                &root,
                &[],
            )
        }
        "version" => run_version_command(&args[1..]),
        other => Err(format!(
            "unknown subcommand `{other}` (run `cargo xtask help`)"
        )),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask error: {err}");
            ExitCode::FAILURE
        }
    }
}
