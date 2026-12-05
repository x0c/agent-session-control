//! Standalone native JSON CLI for `agent-session-control`.
//!
//! Machine contract: non-TTY or `--json` prints exactly one
//! `{ok, data, error, meta}` envelope on stdout with a stable exit code (`0`–`6`);
//! diagnostics go to stderr. `acp` keeps stdout strictly protocol-only.

use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use asc_core::describe::describe_commands;
use asc_core::errors::{ok_envelope, ControlError, EXIT_USAGE};
use asc_core::runtime::{
    build_create_plan, build_resume_plan, describe_runtimes, CreatePlanOptions, ResumePlanOptions,
    ResumeSessionMapping,
};
use asc_core::{sesskit_core_linked, PACKAGE_NAME, VERSION};
use clap::{error::ErrorKind, Parser, Subcommand};
use serde_json::{json, Map, Value};

#[derive(Debug, Parser)]
#[command(
    name = PACKAGE_NAME,
    about = "Reusable coding-agent session control: pure launch plans, durable audited runs, and evidence correlation.",
    disable_version_flag = true
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Print package and runtime versions. Offline.
    Version {
        /// Force machine JSON output even on a TTY.
        #[arg(long)]
        json: bool,
    },
    /// Machine-readable command/parameter reference from the live parser.
    Describe {
        /// Force machine JSON output even on a TTY.
        #[arg(long)]
        json: bool,
        /// Describe one command only.
        #[arg(long)]
        command: Option<String>,
    },
    /// Read-only environment checks: extras, runtimes, state root.
    Doctor {
        /// Force machine JSON output even on a TTY.
        #[arg(long)]
        json: bool,
        /// Isolated state root for this consumer.
        #[arg(long)]
        root: Option<String>,
        /// Namespace inside the state root.
        #[arg(long, default_value = "default")]
        namespace: String,
    },
    /// Pure launch/resume plan commands.
    Plan {
        #[command(subcommand)]
        command: PlanCommands,
    },
    /// Serve one runtime as an ACP agent over stdio (protocol-only stdout).
    Acp {
        #[arg(long)]
        runtime: String,
        #[arg(long)]
        root: Option<String>,
        #[arg(long, default_value = "default")]
        namespace: String,
        #[arg(long, default_value = "acp-client")]
        actor: String,
    },
}

#[derive(Debug, Subcommand)]
enum PlanCommands {
    /// Pure fresh-launch plan (argv/cwd); never launches or writes state.
    Create {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        runtime: String,
        #[arg(long)]
        cwd: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Pure native-resume plan for an exact session mapping; never launches.
    Resume {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        runtime: String,
        #[arg(long = "session-id")]
        session_id: String,
        #[arg(long)]
        path: String,
        #[arg(long)]
        cwd: String,
    },
}

fn meta_extra() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("version".into(), Value::String(VERSION.to_string()));
    map.insert("package".into(), Value::String(PACKAGE_NAME.to_string()));
    map
}

fn wants_json(flag: bool) -> bool {
    flag || !io::stdout().is_terminal()
}

fn emit_ok(data: Value, json_flag: bool) -> i32 {
    if wants_json(json_flag) {
        let env = ok_envelope(data, meta_extra());
        if let Ok(line) = serde_json::to_string(&env) {
            let _ = writeln!(io::stdout(), "{line}");
        }
    } else if let Some(obj) = data.as_object() {
        for (k, v) in obj {
            if v.is_object() || v.is_array() {
                if let Ok(rendered) = serde_json::to_string(v) {
                    let _ = writeln!(io::stdout(), "{k}: {rendered}");
                }
            } else if let Some(s) = v.as_str() {
                let _ = writeln!(io::stdout(), "{k}: {s}");
            } else {
                let _ = writeln!(io::stdout(), "{k}: {v}");
            }
        }
    } else if let Ok(rendered) = serde_json::to_string(&data) {
        let _ = writeln!(io::stdout(), "{rendered}");
    }
    0
}

fn emit_error(err: &ControlError) -> i32 {
    let env = err.to_envelope(meta_extra());
    if let Ok(line) = serde_json::to_string(&env) {
        let _ = writeln!(io::stdout(), "{line}");
    }
    err.cli_exit_code()
}

fn default_state_root() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join(PACKAGE_NAME).join("control");
        }
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    home.join(".config").join(PACKAGE_NAME).join("control")
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn validate_cwd(raw: &str) -> Result<String, ControlError> {
    let expanded = expand_tilde(raw);
    if !expanded.is_absolute() {
        return Err(ControlError::usage(
            "--cwd must be an absolute project path.",
        ));
    }
    let resolved = std::fs::canonicalize(&expanded).map_err(|_| {
        ControlError::not_found(format!(
            "The project directory does not exist: {}.",
            expanded.display()
        ))
    })?;
    if !resolved.is_dir() {
        return Err(ControlError::not_found(format!(
            "The project directory does not exist: {}.",
            resolved.display()
        )));
    }
    Ok(resolved.to_string_lossy().to_string())
}

fn path_writable(path: &Path) -> bool {
    let target = if path.exists() {
        path
    } else {
        match path.parent() {
            Some(p) => p,
            None => return false,
        }
    };
    let Ok(meta) = std::fs::metadata(target) else {
        return false;
    };
    !meta.permissions().readonly()
}

fn cmd_version() -> Value {
    json!({
        "package": PACKAGE_NAME,
        "version": VERSION,
        "implementation": "rust",
        "acp_baseline": asc_acp::ACP_SCHEMA_BASELINE,
    })
}

fn cmd_doctor(root: Option<&str>, namespace: &str) -> Value {
    let resolved_root = match root {
        Some(r) => expand_tilde(r),
        None => default_state_root().join(namespace),
    };
    let exists = resolved_root.exists();
    let writable = path_writable(&resolved_root);

    json!({
        "package": {
            "name": PACKAGE_NAME,
            "version": VERSION,
        },
        "implementation": "rust",
        "extras": {
            "acp": format!("planned ({})", asc_acp::ACP_SCHEMA_BASELINE),
            "history": if sesskit_core_linked() { "installed" } else { "missing" },
        },
        "engine": "m2-core-store",
        "runtimes": describe_runtimes(),
        "root": {
            "path": resolved_root.to_string_lossy(),
            "exists": exists,
            "writable": writable,
        },
    })
}

fn cmd_plan_create(runtime: &str, cwd: &str, model: Option<&str>) -> Result<Value, ControlError> {
    let resolved_cwd = validate_cwd(cwd)?;
    let plan = build_create_plan(
        runtime,
        Some(&resolved_cwd),
        &CreatePlanOptions {
            model,
            ..Default::default()
        },
    )?;
    Ok(json!({
        "dry_run": true,
        "status": "planned",
        "launch": plan.to_json(false),
    }))
}

fn cmd_plan_resume(
    runtime: &str,
    session_id: &str,
    path: &str,
    cwd: &str,
) -> Result<Value, ControlError> {
    let plan = build_resume_plan(
        runtime,
        &ResumeSessionMapping {
            id: Some(session_id),
            path: Some(path),
            cwd: Some(cwd),
        },
        &ResumePlanOptions::default(),
    )?;
    Ok(json!({
        "dry_run": true,
        "status": "planned",
        "launch": plan.to_json(false),
    }))
}

fn is_acp_invocation(args: &[String]) -> bool {
    args.get(1).is_some_and(|arg| arg == "acp")
}

fn run() -> i32 {
    let raw_args: Vec<String> = env::args().collect();
    let cli = match Cli::try_parse_from(&raw_args) {
        Ok(cli) => cli,
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return 0;
            }
            let _ = write!(io::stderr(), "{err}");
            if !is_acp_invocation(&raw_args) {
                let control_err = ControlError::usage(err.to_string().trim().to_string())
                    .with_hint(
                        "Run the describe command from next_commands for the exact flags and examples.",
                    )
                    .with_next_commands(vec![format!("{PACKAGE_NAME} describe --json")]);
                return emit_error(&control_err);
            }
            return EXIT_USAGE;
        }
    };

    match cli.command {
        Commands::Version { json } => emit_ok(cmd_version(), json),
        Commands::Describe { json, command } => match describe_commands(command.as_deref()) {
            Ok(data) => emit_ok(data, json),
            Err(err) => emit_error(&err),
        },
        Commands::Doctor {
            json,
            root,
            namespace,
        } => emit_ok(cmd_doctor(root.as_deref(), &namespace), json),
        Commands::Plan { command } => match command {
            PlanCommands::Create {
                json,
                runtime,
                cwd,
                model,
            } => match cmd_plan_create(&runtime, &cwd, model.as_deref()) {
                Ok(data) => emit_ok(data, json),
                Err(err) => emit_error(&err),
            },
            PlanCommands::Resume {
                json,
                runtime,
                session_id,
                path,
                cwd,
            } => match cmd_plan_resume(&runtime, &session_id, &path, &cwd) {
                Ok(data) => emit_ok(data, json),
                Err(err) => emit_error(&err),
            },
        },
        Commands::Acp { .. } => {
            let _ = writeln!(
                io::stderr(),
                "{PACKAGE_NAME} acp: ACP v1 stdio server is scheduled for Milestone M4 ({})",
                asc_acp::ACP_SCHEMA_BASELINE
            );
            1
        }
    }
}

fn main() -> ExitCode {
    ExitCode::from(run().clamp(0, 255) as u8)
}
