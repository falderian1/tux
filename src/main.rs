use anyhow::{Context, Result};
use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::Terminal;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, Read, Seek, SeekFrom, Stdout, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};
use tux::app::App;
use tux::backend::{self, Backend};
use tux::config::{self, Config, Keymap};
use tux::external_editor::{self, EditFailure, EditRequest, ValidationContext};
use tux::poller::{self, PollCmd, PollMsg};
use tux::snapshot;
use tux::state::{self, ServiceState};
use tux::ui;
use tux::workspaces::{self, WorkspaceEntry};

type Term = Terminal<CrosstermBackend<Stdout>>;

#[derive(Parser, Debug)]
#[command(name = "tux", version, about = "service manager TUI")]
struct Cli {
    /// Path to tux.json (default: search cwd and parents)
    #[arg(short = 'c', long = "config", global = true)]
    config: Option<PathBuf>,
    /// Pick a registered workspace instead of using the local config
    #[arg(long = "workspaces")]
    workspaces: bool,
    /// Limit services to a named profile from the config
    #[arg(long, global = true)]
    profile: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Write a starter tux.json config
    Init {
        /// Destination path (default: ./tux.json or -c PATH)
        path: Option<PathBuf>,
        /// Overwrite an existing config file
        #[arg(long)]
        force: bool,
        /// Session name in the starter config
        #[arg(long, default_value = "myapp")]
        session: String,
    },
    /// Bootstrap or reconcile and autostart, print summary, exit
    Up {
        /// Start only NAME and its transitive dependencies
        #[arg(long, conflicts_with = "group")]
        only: Option<String>,
        /// Start services in GROUP (repeatable) and their transitive dependencies
        #[arg(long)]
        group: Vec<String>,
        /// Wait for each launched service to become ready before continuing
        #[arg(long)]
        wait: bool,
        /// Maximum seconds to wait per service with --wait (default: ready_timeout_secs)
        #[arg(long, requires = "wait")]
        timeout: Option<u64>,
    },
    /// Kill the session
    Down {
        /// Stop every tux supervisor/session and clear the workspace registry
        #[arg(long)]
        all: bool,
        /// Wait until the session has stopped
        #[arg(long)]
        wait: bool,
        /// Maximum seconds to wait with --wait (default: stop_timeout_secs)
        #[arg(long, requires = "wait")]
        timeout: Option<u64>,
    },
    /// Print service status
    Status {
        /// Optional service name filter
        name: Option<String>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Filter to services in GROUP (repeatable)
        #[arg(long)]
        group: Vec<String>,
        /// Filter to services in STATE: running, idle, crashed or missing (repeatable)
        #[arg(long)]
        state: Vec<String>,
    },
    /// Show resolved environment for a service
    Env {
        /// Service name (omit with --all)
        #[arg(conflicts_with = "all")]
        name: Option<String>,
        /// Show environments for every configured service
        #[arg(long)]
        all: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Print variable names only
        #[arg(long)]
        keys: bool,
    },
    /// List configured service groups
    Groups {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List configured service ports, live reachability and conflicts
    Ports {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Export the service dependency graph
    Graph {
        /// Output format: text, dot, mermaid or json
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Follow a service log
    Attach { name: String },
    /// Show dependency-first launch order for a service
    Plan {
        name: String,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List services that depend on NAME
    Dependents {
        name: String,
        /// Include indirect dependents at every depth
        #[arg(long)]
        transitive: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Send the start command to a service
    Start {
        name: String,
        /// Also start missing transitive dependencies first
        #[arg(long)]
        with_deps: bool,
        /// Wait until the service (or each started dependency) is ready
        #[arg(long)]
        wait: bool,
        /// Maximum seconds to wait per service with --wait
        #[arg(long, requires = "wait")]
        timeout: Option<u64>,
    },
    /// Send Ctrl+C to a service
    Stop {
        name: String,
        /// Also stop transitive dependents first
        #[arg(long)]
        with_dependents: bool,
        /// Wait until the service has stopped
        #[arg(long)]
        wait: bool,
        /// Maximum seconds to wait with --wait (default: service stop_timeout_secs)
        #[arg(long, requires = "wait")]
        timeout: Option<u64>,
    },
    /// Wait until services are running and their health probes pass
    Wait {
        /// Service name (omit with --all or --group)
        #[arg(conflicts_with_all = ["all", "group"])]
        name: Option<String>,
        /// Wait for every configured service in dependency-first order
        #[arg(long)]
        all: bool,
        /// Wait for services in GROUP and their dependencies (repeatable)
        #[arg(long)]
        group: Vec<String>,
        /// Maximum seconds to wait for each service (default: ready_timeout_secs)
        #[arg(long)]
        timeout: Option<u64>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop a running service if needed, then start it again
    Restart {
        name: String,
        /// Wait until the restarted service is ready
        #[arg(long)]
        wait: bool,
        /// Maximum seconds to wait with --wait
        #[arg(long, requires = "wait")]
        timeout: Option<u64>,
    },
    /// Print a service log, list log files, or follow new output
    Logs {
        /// Service name (optional with --list)
        name: Option<String>,
        /// List log files and rotated backup sizes instead of printing content
        #[arg(long, conflicts_with_all = ["name", "follow", "grep", "output"])]
        list: bool,
        /// Emit machine-readable JSON with --list
        #[arg(long, requires = "list")]
        json: bool,
        /// Number of trailing lines to print
        #[arg(long, default_value_t = 100)]
        lines: usize,
        /// Keep printing lines appended to the log
        #[arg(long)]
        follow: bool,
        /// Print only lines matching this regular expression (live with --follow)
        #[arg(long)]
        grep: Option<String>,
        /// Write the selected log tail to PATH
        #[arg(long, conflicts_with = "follow")]
        output: Option<PathBuf>,
    },
    /// Check config, workspace, log directory, services, and tasks
    Doctor {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Treat warnings as failures too
        #[arg(long)]
        strict: bool,
    },
    /// List configured profiles and their resolved services
    Profiles {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Show or reset the saved workspace snapshot
    Snapshot {
        #[command(subcommand)]
        action: SnapshotCmd,
    },
    /// Validate configuration without starting services
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// List or run configured custom tasks
    Task {
        #[command(subcommand)]
        action: TaskCmd,
    },
    /// Inspect and maintain the registered workspace list
    Workspaces {
        #[command(subcommand)]
        action: WorkspacesCmd,
    },
}

#[derive(Subcommand, Debug)]
enum WorkspacesCmd {
    /// Print registered workspaces
    List {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Register a config path as a workspace
    Add { path: PathBuf },
    /// Remove a config path from the registry
    Remove { path: PathBuf },
    /// Drop missing, invalid and duplicate registry entries
    Prune {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum SnapshotCmd {
    /// Print the saved workspace snapshot
    Show {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete the saved workspace snapshot
    Reset,
}

#[derive(Subcommand, Debug)]
enum ConfigCmd {
    /// Parse and validate tux.json
    Validate {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Print the resolved config with effective profile and masked secrets
    Show {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Show real environment values instead of masking them
        #[arg(long)]
        secrets: bool,
        /// Show only the named service
        #[arg(long, conflicts_with = "task")]
        service: Option<String>,
        /// Show only the named task
        #[arg(long)]
        task: Option<String>,
    },
    /// Canonically format tux.json
    Fmt {
        /// Exit non-zero when the file is not already formatted
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand, Debug)]
enum TaskCmd {
    /// Print configured tasks
    List {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Run a configured task and stream its output
    Run {
        name: String,
        /// Print the ordered task plan without running commands
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON (requires --dry-run)
        #[arg(long, requires = "dry_run")]
        json: bool,
    },
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("__supervise") {
        let socket = std::env::args().nth(2).filter(|s| !s.is_empty());
        if let Err(e) = tux::backend::run_supervisor(socket) {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(e) = run() {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            let code = match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => 0,
                _ => 1,
            };
            std::process::exit(code);
        }
    };
    if let Some(Cmd::Init {
        path,
        force,
        session,
    }) = &cli.cmd
    {
        let target = path
            .clone()
            .or_else(|| cli.config.clone())
            .unwrap_or_else(|| PathBuf::from("tux.json"));
        return cmd_init(&target, *force, session);
    }
    if let Some(Cmd::Workspaces { action }) = &cli.cmd {
        return cmd_workspaces(action);
    }
    if matches!(cli.cmd, Some(Cmd::Down { all: true, .. })) {
        return cmd_down_all();
    }
    let cfg_path = match cli.config {
        Some(p) => p,
        None if cli.workspaces => {
            let entries = workspaces::registered_entries();
            if cli.cmd.is_some() {
                if entries.len() == 1 {
                    entries[0].path.clone()
                } else if entries.is_empty() {
                    anyhow::bail!(
                        "no workspaces registered yet; run tux in a project directory or with -c PATH once"
                    );
                } else {
                    anyhow::bail!("multiple workspaces registered; pass -c PATH for this command");
                }
            } else {
                match pick_workspace(&entries)? {
                    Some(path) => path,
                    None => return Ok(()),
                }
            }
        }
        None => {
            let cwd = std::env::current_dir().context("cannot determine current directory")?;
            match config::discover(&cwd) {
                Ok(path) => path,
                Err(err) => {
                    let entries = workspaces::registered_entries();
                    if cli.cmd.is_some() {
                        if entries.len() == 1 {
                            entries[0].path.clone()
                        } else if entries.is_empty() {
                            return Err(err.context(
                                "run tux in a project directory or with -c PATH once to register it",
                            ));
                        } else {
                            anyhow::bail!(
                                "multiple workspaces registered; pass -c PATH for this command"
                            );
                        }
                    } else {
                        match pick_workspace(&entries)? {
                            Some(path) => path,
                            None => return Ok(()),
                        }
                    }
                }
            }
        }
    };
    if let Some(Cmd::Config { action }) = &cli.cmd {
        return match action {
            ConfigCmd::Validate { json } => {
                cmd_config_validate(&cfg_path, cli.profile.as_deref(), *json)
            }
            ConfigCmd::Show {
                json,
                secrets,
                service,
                task,
            } => cmd_config_show(
                &cfg_path,
                cli.profile.as_deref(),
                *json,
                *secrets,
                service.as_deref(),
                task.as_deref(),
            ),
            ConfigCmd::Fmt { check } => cmd_config_fmt(&cfg_path, *check),
        };
    }
    let mut cfg = config::load(&cfg_path)?;
    if let Some(Cmd::Profiles { json }) = &cli.cmd {
        return cmd_profiles(&cfg, *json);
    }
    cfg.apply_effective_profile(cli.profile.as_deref())?;
    workspaces::register(&cfg_path);
    let backend = Backend::new(cfg.socket.clone());

    match cli.cmd {
        Some(Cmd::Up {
            only,
            group,
            wait,
            timeout,
        }) => cmd_up(&cfg, &backend, only.as_deref(), &group, wait, timeout),
        Some(Cmd::Down { wait, timeout, .. }) => cmd_down(&cfg, &backend, wait, timeout),
        Some(Cmd::Status {
            name,
            json,
            group,
            state,
        }) => cmd_status(&cfg, &backend, name.as_deref(), json, &group, &state),
        Some(Cmd::Env {
            name,
            all,
            json,
            keys,
        }) => cmd_env(&cfg, name.as_deref(), all, json, keys),
        Some(Cmd::Groups { json }) => cmd_groups(&cfg, json),
        Some(Cmd::Ports { json }) => cmd_ports(&cfg, json),
        Some(Cmd::Graph { format }) => cmd_graph(&cfg, &format),
        Some(Cmd::Attach { name }) => cmd_attach(&cfg, &backend, &name),
        Some(Cmd::Plan { name, json }) => cmd_plan(&cfg, &name, json),
        Some(Cmd::Dependents {
            name,
            transitive,
            json,
        }) => cmd_dependents(&cfg, &name, transitive, json),
        Some(Cmd::Start {
            name,
            with_deps,
            wait,
            timeout,
        }) => cmd_start(&cfg, &backend, &name, with_deps, wait, timeout),
        Some(Cmd::Stop {
            name,
            with_dependents,
            wait,
            timeout,
        }) => cmd_stop(&cfg, &backend, &name, with_dependents, wait, timeout),
        Some(Cmd::Wait {
            name,
            all,
            group,
            timeout,
            json,
        }) => cmd_wait(&cfg, &backend, name.as_deref(), all, &group, timeout, json),
        Some(Cmd::Restart {
            name,
            wait,
            timeout,
        }) => cmd_restart(&cfg, &backend, &name, wait, timeout),
        Some(Cmd::Logs {
            name,
            list,
            json,
            lines,
            follow,
            grep,
            output,
        }) => cmd_logs(
            &cfg,
            LogOptions {
                name: name.as_deref(),
                list,
                json,
                lines,
                follow,
                grep: grep.as_deref(),
                output: output.as_deref(),
            },
        ),
        Some(Cmd::Doctor { json, strict }) => cmd_doctor(&cfg, &backend, json, strict),
        Some(Cmd::Init { .. }) => unreachable!("handled before config load"),
        Some(Cmd::Config { .. }) => unreachable!("handled before config load"),
        Some(Cmd::Workspaces { .. }) => unreachable!("handled before config load"),
        Some(Cmd::Profiles { .. }) => unreachable!("handled before profile application"),
        Some(Cmd::Snapshot { action }) => cmd_snapshot(&cfg, &action),
        Some(Cmd::Task { action }) => cmd_task(&cfg, &action),
        None => run_workspace_tui(cfg, backend),
    }
}

fn run_workspace_tui(mut cfg: Config, mut backend: Backend) -> Result<()> {
    loop {
        let Some(next_path) = cmd_tui(&cfg, backend)? else {
            return Ok(());
        };
        let mut next_cfg = config::load(&next_path)?;
        if let Some(profile) = cfg.active_profile.as_deref() {
            next_cfg.apply_profile(profile)?;
        }
        workspaces::register(&next_path);
        backend = Backend::new(next_cfg.socket.clone());
        cfg = next_cfg;
    }
}

fn cmd_up(
    cfg: &Config,
    backend: &Backend,
    only: Option<&str>,
    groups: &[String],
    wait: bool,
    timeout: Option<u64>,
) -> Result<()> {
    if let Some(w) = backend.version_warning()? {
        eprintln!("{w}");
    }
    validate_groups(cfg, groups)?;
    let selected = only.is_some() || !groups.is_empty();
    let ordered: Vec<usize> = if let Some(name) = only {
        config::service_plan(&cfg.services, name)?
            .into_iter()
            .map(|svc| {
                cfg.services
                    .iter()
                    .position(|s| s.name == svc.name)
                    .expect("plan entries come from services")
            })
            .collect()
    } else {
        let included: Option<HashSet<String>> = if groups.is_empty() {
            None
        } else {
            let mut names = HashSet::new();
            for svc in &cfg.services {
                if svc.groups.iter().any(|g| groups.contains(g)) {
                    for planned in config::service_plan(&cfg.services, &svc.name)? {
                        names.insert(planned.name.clone());
                    }
                }
            }
            Some(names)
        };
        config::service_topological_order(&cfg.services)?
            .into_iter()
            .filter(|svc| match &included {
                Some(names) => names.contains(&svc.name),
                None => true,
            })
            .map(|svc| {
                cfg.services
                    .iter()
                    .position(|s| s.name == svc.name)
                    .expect("plan entries come from services")
            })
            .collect()
    };
    let rec = backend::reconcile(backend, cfg)?;
    for w in &rec.warnings {
        eprintln!("warning: {w}");
    }
    let panes = backend.poll_panes(&cfg.session)?;
    let mut started = vec![false; cfg.services.len()];
    let mut failed = vec![false; cfg.services.len()];
    for &i in &ordered {
        let svc = &cfg.services[i];
        if !selected && !svc.autostart {
            continue;
        }
        let running = rec.ids[i]
            .as_ref()
            .and_then(|(w, p)| panes.iter().find(|o| &o.window_id == w && &o.pane_id == p))
            .map(|o| matches!(state::classify(Some(o)), ServiceState::Running(_)))
            .unwrap_or(false);
        if running {
            if wait {
                wait_ready(cfg, backend, svc, timeout)?;
            }
            continue;
        }
        if let Some((_, pane)) = &rec.ids[i] {
            let cwd = svc.cwd.to_string_lossy();
            match backend::start_tracked_service(
                backend,
                &cfg.session,
                &svc.name,
                &cwd,
                &svc.cmd,
                pane,
            ) {
                Ok(()) => {
                    started[i] = true;
                    if wait {
                        wait_ready(cfg, backend, svc, timeout)?;
                    }
                }
                Err(e) => {
                    failed[i] = true;
                    eprintln!("warning: {}: start failed: {e}", svc.name);
                }
            }
        } else {
            failed[i] = true;
        }
    }
    let output: Vec<usize> = if selected {
        ordered
    } else {
        (0..cfg.services.len()).collect()
    };
    for i in output {
        let svc = &cfg.services[i];
        let status = if failed[i] {
            "failed"
        } else if started[i] {
            "started"
        } else if rec.created[i] {
            "created"
        } else {
            "existing"
        };
        println!("{}: {}", svc.name, status);
    }
    if failed.iter().any(|f| *f) {
        anyhow::bail!("one or more services failed to start");
    }
    Ok(())
}

fn cmd_plan(cfg: &Config, name: &str, json: bool) -> Result<()> {
    find_service(cfg, name)?;
    let plan = config::service_plan(&cfg.services, name)?;
    if json {
        let mut out = String::from("{\"service\":");
        out.push_str(&json_str(name));
        out.push_str(",\"plan\":[");
        for (i, svc) in plan.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&json_str(&svc.name));
        }
        out.push_str("]}");
        println!("{out}");
    } else {
        for (i, svc) in plan.iter().enumerate() {
            println!("{}. {}", i + 1, svc.name);
        }
    }
    Ok(())
}

fn cmd_dependents(cfg: &Config, name: &str, transitive: bool, json: bool) -> Result<()> {
    find_service(cfg, name)?;
    let names: Vec<&str> = if transitive {
        config::service_shutdown_plan(&cfg.services, name)?
            .into_iter()
            .filter(|svc| svc.name != name)
            .map(|svc| svc.name.as_str())
            .collect()
    } else {
        config::direct_dependents(&cfg.services, name)
    };
    if json {
        let mut out = String::from("{\"service\":");
        out.push_str(&json_str(name));
        out.push_str(",\"dependents\":[");
        for (i, dep) in names.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&json_str(dep));
        }
        out.push_str("]}");
        println!("{out}");
    } else if names.is_empty() {
        println!("no dependents");
    } else {
        for dep in names {
            println!("{dep}");
        }
    }
    Ok(())
}

fn service_env_json(svc: &config::ServiceCfg, keys: bool) -> String {
    let env: BTreeMap<&str, &str> = svc
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut out = String::from("{");
    out.push_str(&format!("\"service\":{},", json_str(&svc.name)));
    if keys {
        out.push_str("\"keys\":[");
        for (i, key) in env.keys().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&json_str(key));
        }
        out.push(']');
    } else {
        out.push_str("\"env\":{");
        for (i, (key, value)) in env.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!("{}:{}", json_str(key), json_str(value)));
        }
        out.push('}');
    }
    out.push('}');
    out
}

fn cmd_env(cfg: &Config, name: Option<&str>, all: bool, json: bool, keys: bool) -> Result<()> {
    let targets: Vec<&config::ServiceCfg> = if all {
        cfg.services.iter().collect()
    } else {
        match name {
            Some(name) => vec![find_service(cfg, name)?],
            None => anyhow::bail!("specify a service name or --all"),
        }
    };
    if json {
        if all {
            let mut out = String::from("{\"services\":[");
            for (i, svc) in targets.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&service_env_json(svc, keys));
            }
            out.push_str("]}");
            println!("{out}");
        } else {
            println!("{}", service_env_json(targets[0], keys));
        }
        return Ok(());
    }
    for (i, svc) in targets.iter().enumerate() {
        if all {
            if i > 0 {
                println!();
            }
            println!("{}:", svc.name);
        }
        let env: BTreeMap<&str, &str> = svc
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if keys {
            for key in env.keys() {
                println!("{key}");
            }
        } else {
            for (key, value) in &env {
                println!("{key}={value}");
            }
        }
    }
    Ok(())
}

fn cmd_groups(cfg: &Config, json: bool) -> Result<()> {
    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for svc in &cfg.services {
        for group in &svc.groups {
            groups
                .entry(group.as_str())
                .or_default()
                .push(svc.name.as_str());
        }
    }
    if json {
        let mut out = String::from("{\"groups\":[");
        for (i, (name, services)) in groups.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!("{{\"name\":{},\"services\":[", json_str(name)));
            for (j, svc) in services.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&json_str(svc));
            }
            out.push_str("]}");
        }
        out.push_str("]}");
        println!("{out}");
    } else if groups.is_empty() {
        println!("no groups configured");
    } else {
        for (name, services) in &groups {
            println!("{name}: {}", services.join(", "));
        }
    }
    Ok(())
}

fn cmd_ports(cfg: &Config, json: bool) -> Result<()> {
    let mut by_port: BTreeMap<u16, Vec<&tux::config::ServiceCfg>> = BTreeMap::new();
    for svc in &cfg.services {
        if let Some(port) = svc.port {
            by_port.entry(port).or_default().push(svc);
        }
    }
    if json {
        let mut out = String::from("{\"ports\":[");
        for (i, (port, services)) in by_port.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let names: Vec<&str> = services.iter().map(|s| s.name.as_str()).collect();
            let first = services[0];
            let target = poller::HealthTarget {
                service: first.name.clone(),
                port: *port,
                path: first.health_path.clone(),
                timeout_ms: first.health_timeout_ms,
                expect: first.health_expect.clone(),
            };
            let reachable = poller::probe_health(&target);
            out.push_str("{\"port\":");
            out.push_str(&port.to_string());
            out.push_str(",\"services\":[");
            for (j, name) in names.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&json_str(name));
            }
            out.push_str("],\"duplicate\":");
            out.push_str(if services.len() > 1 { "true" } else { "false" });
            out.push_str(",\"reachable\":");
            out.push_str(if reachable { "true" } else { "false" });
            out.push('}');
        }
        out.push_str("]}");
        println!("{out}");
        return Ok(());
    }
    if by_port.is_empty() {
        println!("no ports configured");
        return Ok(());
    }
    for (port, services) in &by_port {
        let first = services[0];
        let target = poller::HealthTarget {
            service: first.name.clone(),
            port: *port,
            path: first.health_path.clone(),
            timeout_ms: first.health_timeout_ms,
            expect: first.health_expect.clone(),
        };
        let reachable = poller::probe_health(&target);
        let names = services
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let duplicate = if services.len() > 1 {
            " · duplicate"
        } else {
            ""
        };
        println!(
            "{port}\t{}\t{names}{duplicate}",
            if reachable {
                "reachable"
            } else {
                "unreachable"
            }
        );
    }
    Ok(())
}

fn cmd_graph(cfg: &Config, format: &str) -> Result<()> {
    match format {
        "text" => {
            for svc in &cfg.services {
                if svc.depends_on.is_empty() {
                    println!("{}", svc.name);
                } else {
                    println!("{} -> {}", svc.name, svc.depends_on.join(", "));
                }
            }
        }
        "dot" => {
            println!("digraph tux {{");
            for svc in &cfg.services {
                for dep in &svc.depends_on {
                    println!("  \"{}\" -> \"{}\";", svc.name, dep);
                }
                if svc.depends_on.is_empty() {
                    println!("  \"{}\";", svc.name);
                }
            }
            println!("}}");
        }
        "mermaid" => {
            println!("graph TD");
            for svc in &cfg.services {
                if svc.depends_on.is_empty() {
                    println!("  {}", svc.name);
                } else {
                    for dep in &svc.depends_on {
                        println!("  {} --> {}", svc.name, dep);
                    }
                }
            }
        }
        "json" => {
            let mut out = format!("{{\"session\":{},\"services\":[", json_str(&cfg.session));
            for (i, svc) in cfg.services.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str("{\"name\":");
                out.push_str(&json_str(&svc.name));
                out.push_str(",\"depends_on\":[");
                for (j, dep) in svc.depends_on.iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    out.push_str(&json_str(dep));
                }
                out.push_str("],\"groups\":[");
                for (j, group) in svc.groups.iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    out.push_str(&json_str(group));
                }
                out.push_str("],\"port\":");
                match svc.port {
                    Some(port) => out.push_str(&port.to_string()),
                    None => out.push_str("null"),
                }
                out.push('}');
            }
            out.push_str("]}");
            println!("{out}");
        }
        other => {
            anyhow::bail!("unknown graph format {other:?} (expected text, dot, mermaid or json)")
        }
    }
    Ok(())
}

fn cmd_task(cfg: &Config, action: &TaskCmd) -> Result<()> {
    match action {
        TaskCmd::List { json } => {
            if *json {
                let mut out = String::from("{\"tasks\":[");
                for (i, task) in cfg.tasks.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str("{\"name\":");
                    out.push_str(&json_str(&task.name));
                    out.push_str(",\"cmd\":");
                    out.push_str(&json_str(&task.cmd));
                    if let Some(description) = &task.description {
                        out.push_str(",\"description\":");
                        out.push_str(&json_str(description));
                    }
                    out.push_str(",\"cwd\":");
                    out.push_str(&json_str(&task.cwd.to_string_lossy()));
                    out.push_str(",\"depends_on\":[");
                    for (j, dep) in task.depends_on.iter().enumerate() {
                        if j > 0 {
                            out.push(',');
                        }
                        out.push_str(&json_str(dep));
                    }
                    out.push_str("],\"timeout_secs\":");
                    match task.timeout_secs {
                        Some(secs) => out.push_str(&secs.to_string()),
                        None => out.push_str("null"),
                    }
                    out.push_str(",\"retries\":");
                    out.push_str(&task.retries.to_string());
                    out.push_str(",\"env\":{");
                    for (j, (key, value)) in task.env.iter().enumerate() {
                        if j > 0 {
                            out.push(',');
                        }
                        out.push_str(&json_str(key));
                        out.push(':');
                        out.push_str(&json_str(value));
                    }
                    out.push_str("}}");
                }
                out.push_str("]}");
                println!("{out}");
            } else if cfg.tasks.is_empty() {
                println!("no tasks configured");
            } else {
                for task in &cfg.tasks {
                    let mut extra = String::new();
                    if let Some(description) = &task.description {
                        extra.push_str(&format!("  description: {description}"));
                    }
                    if !task.depends_on.is_empty() {
                        extra.push_str(&format!("  deps: {}", task.depends_on.join(",")));
                    }
                    if let Some(secs) = task.timeout_secs {
                        extra.push_str(&format!("  timeout: {secs}s"));
                    }
                    if task.retries > 0 {
                        extra.push_str(&format!("  retries: {}", task.retries));
                    }
                    if !task.env.is_empty() {
                        let keys: Vec<&str> = task.env.iter().map(|(k, _)| k.as_str()).collect();
                        extra.push_str(&format!("  env: {}", keys.join(",")));
                    }
                    println!(
                        "{:<16} {:<40} {}{}",
                        task.name,
                        task.cmd,
                        task.cwd.display(),
                        extra
                    );
                }
            }
            Ok(())
        }
        TaskCmd::Run {
            name,
            dry_run,
            json,
        } => {
            let plan = config::task_plan(&cfg.tasks, name)?;
            if *dry_run {
                if *json {
                    let mut out = String::from("{\"task\":");
                    out.push_str(&json_str(name));
                    out.push_str(",\"steps\":[");
                    for (i, task) in plan.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push_str("{\"name\":");
                        out.push_str(&json_str(&task.name));
                        out.push_str(",\"cmd\":");
                        out.push_str(&json_str(&task.cmd));
                        if let Some(description) = &task.description {
                            out.push_str(",\"description\":");
                            out.push_str(&json_str(description));
                        }
                        out.push_str(",\"cwd\":");
                        out.push_str(&json_str(&task.cwd.to_string_lossy()));
                        out.push_str(",\"depends_on\":[");
                        for (j, dep) in task.depends_on.iter().enumerate() {
                            if j > 0 {
                                out.push(',');
                            }
                            out.push_str(&json_str(dep));
                        }
                        out.push_str("],\"timeout_secs\":");
                        match task.timeout_secs {
                            Some(secs) => out.push_str(&secs.to_string()),
                            None => out.push_str("null"),
                        }
                        out.push_str(",\"retries\":");
                        out.push_str(&task.retries.to_string());
                        out.push_str(",\"env\":{");
                        for (j, (key, value)) in task.env.iter().enumerate() {
                            if j > 0 {
                                out.push(',');
                            }
                            out.push_str(&json_str(key));
                            out.push(':');
                            out.push_str(&json_str(value));
                        }
                        out.push_str("}}");
                    }
                    out.push_str("]}");
                    println!("{out}");
                } else {
                    for (i, task) in plan.iter().enumerate() {
                        let mut extra = String::new();
                        if let Some(description) = &task.description {
                            extra.push_str(&format!("  description: {description}"));
                        }
                        if !task.depends_on.is_empty() {
                            extra.push_str(&format!("  deps: {}", task.depends_on.join(",")));
                        }
                        if let Some(secs) = task.timeout_secs {
                            extra.push_str(&format!("  timeout: {secs}s"));
                        }
                        if task.retries > 0 {
                            extra.push_str(&format!("  retries: {}", task.retries));
                        }
                        if !task.env.is_empty() {
                            let keys: Vec<&str> =
                                task.env.iter().map(|(k, _)| k.as_str()).collect();
                            extra.push_str(&format!("  env: {}", keys.join(",")));
                        }
                        println!(
                            "{}. {}: {} (cwd: {}){}",
                            i + 1,
                            task.name,
                            task.cmd,
                            task.cwd.display(),
                            extra
                        );
                    }
                }
                return Ok(());
            }
            use std::os::unix::process::CommandExt;
            for task in plan {
                let attempts = task.retries + 1;
                let mut last_failure: Option<String> = None;
                for attempt in 1..=attempts {
                    let timeout = task.timeout_secs.map(Duration::from_secs);
                    let mut command = Command::new("sh");
                    command
                        .arg("-c")
                        .arg(&task.cmd)
                        .current_dir(&task.cwd)
                        .envs(task.env.iter().cloned())
                        .stdin(Stdio::null())
                        .process_group(0);
                    let mut child = command.spawn().with_context(|| {
                        format!("cannot start task {} in {}", task.name, task.cwd.display())
                    })?;
                    let started = Instant::now();
                    let mut timed_out = None;
                    let status = loop {
                        if let Some(status) = child.try_wait()? {
                            break Some(status);
                        }
                        if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                            kill_task_tree(&mut child);
                            let _ = child.wait();
                            timed_out = Some(task.timeout_secs.unwrap_or_default());
                            break None;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    };
                    if let Some(secs) = timed_out {
                        last_failure = Some(format!("task {} timed out after {secs}s", task.name));
                    } else if status.is_some_and(|status| status.success()) {
                        last_failure = None;
                        break;
                    } else {
                        let code = status.and_then(|s| s.code()).unwrap_or(128);
                        last_failure =
                            Some(format!("task {} failed with exit code {code}", task.name));
                    }
                    if attempt < attempts {
                        eprintln!(
                            "task {} attempt {}/{} failed; retrying",
                            task.name, attempt, attempts
                        );
                    }
                }
                if let Some(err) = last_failure {
                    anyhow::bail!(err);
                }
            }
            Ok(())
        }
    }
}

fn cmd_down(cfg: &Config, backend: &Backend, wait: bool, timeout: Option<u64>) -> Result<()> {
    let secs = if wait {
        let secs = timeout.unwrap_or_else(|| cfg.stop_timeout_secs.clamp(1, 30));
        if secs == 0 {
            anyhow::bail!("timeout must be at least 1 second");
        }
        Some(secs)
    } else {
        None
    };
    backend.kill_session(&cfg.session)?;
    let Some(secs) = secs else {
        return Ok(());
    };
    let deadline = Instant::now() + Duration::from_secs(secs);
    while backend.has_session(&cfg.session)? {
        if Instant::now() >= deadline {
            anyhow::bail!("session {:?} did not stop within {}s", cfg.session, secs);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn cmd_down_all() -> Result<()> {
    let supervisors = Backend::shutdown_all_supervisors();
    workspaces::clear().context("cannot clear workspace registry")?;
    if supervisors == 0 {
        println!("no running tux supervisors; workspace registry cleared");
    } else {
        println!(
            "stopped {supervisors} tux supervisor{}; workspace registry cleared",
            if supervisors == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

fn validate_groups(cfg: &Config, groups: &[String]) -> Result<()> {
    for group in groups {
        if !cfg
            .services
            .iter()
            .any(|svc| svc.groups.iter().any(|g| g == group))
        {
            anyhow::bail!("unknown group {group:?}");
        }
    }
    Ok(())
}

fn find_service<'a>(cfg: &'a Config, name: &str) -> Result<&'a tux::config::ServiceCfg> {
    cfg.services
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("unknown service {name:?}"))
}

fn status_parts(state: &ServiceState) -> (&'static str, Option<String>, Option<i32>) {
    match state {
        ServiceState::Running(cmd) => ("running", Some(cmd.clone()), None),
        ServiceState::Idle => ("idle", None, None),
        ServiceState::Crashed(code) => ("crashed", None, Some(*code)),
        ServiceState::Missing => ("missing", None, None),
        ServiceState::Unknown => ("unknown", None, None),
    }
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn validate_states(states: &[String]) -> Result<()> {
    for state in states {
        if !matches!(state.as_str(), "running" | "idle" | "crashed" | "missing") {
            anyhow::bail!("unknown state {state:?} (expected running, idle, crashed or missing)");
        }
    }
    Ok(())
}

fn cmd_status(
    cfg: &Config,
    backend: &Backend,
    name: Option<&str>,
    json: bool,
    groups: &[String],
    states: &[String],
) -> Result<()> {
    validate_groups(cfg, groups)?;
    validate_states(states)?;
    if let Some(name) = name {
        find_service(cfg, name)?;
    }
    let panes = if backend.has_session(&cfg.session)? {
        Some(backend.poll_panes(&cfg.session)?)
    } else {
        None
    };
    let windows = if panes.is_some() {
        backend.list_windows(&cfg.session).ok()
    } else {
        None
    };
    let selected: Vec<&config::ServiceCfg> = cfg
        .services
        .iter()
        .filter(|svc| {
            name.is_none_or(|wanted| svc.name == wanted)
                && (groups.is_empty() || svc.groups.iter().any(|group| groups.contains(group)))
        })
        .collect();
    let mut rows = Vec::with_capacity(selected.len());
    for svc in selected {
        let obs = panes
            .as_ref()
            .and_then(|ps| ps.iter().find(|p| !p.dead && p.window_name == svc.name));
        let mut state = match (&panes, obs) {
            (None, _) => ServiceState::Missing,
            (Some(_), Some(o)) => state::classify(Some(o)),
            (Some(_), None) => ServiceState::Missing,
        };
        if matches!(state, ServiceState::Idle) {
            let path = backend::exit_status_path(backend, &cfg.session, &svc.name);
            if let Some(code) = backend::read_exit_status(&path) {
                state = state::state_from_exit(code);
            }
        }
        rows.push((svc, state, obs));
    }
    if !states.is_empty() {
        rows.retain(|(_, state, _)| {
            let label = status_parts(state).0;
            states.iter().any(|wanted| wanted == label)
        });
    }
    if json {
        let mut out = String::from("{");
        out.push_str(&format!("\"session\":{},", json_str(&cfg.session)));
        out.push_str("\"services\":[");
        for (i, (svc, state, obs)) in rows.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let (label, process, exit_code) = status_parts(state);
            let running = matches!(state, ServiceState::Running(_));
            let ready = if running {
                match svc.port {
                    Some(port) => poller::probe_health(&poller::HealthTarget {
                        service: svc.name.clone(),
                        port,
                        path: svc.health_path.clone(),
                        timeout_ms: svc.health_timeout_ms,
                        expect: svc.health_expect.clone(),
                    }),
                    None => true,
                }
            } else {
                false
            };
            out.push('{');
            out.push_str(&format!("\"name\":{},", json_str(&svc.name)));
            if let Some(description) = &svc.description {
                out.push_str(&format!("\"description\":{},", json_str(description)));
            }
            out.push_str(&format!("\"state\":{},", json_str(label)));
            out.push_str(&format!("\"ready\":{ready},"));
            out.push_str(&format!("\"autostart\":{},", svc.autostart));
            out.push_str(&format!("\"restart\":{},", json_str(svc.restart.label())));
            out.push_str(&format!("\"wait_for_ready\":{},", svc.wait_for_ready));
            out.push_str("\"depends_on\":[");
            for (j, dep) in svc.depends_on.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&json_str(dep));
            }
            out.push(']');
            if let Some(port) = svc.port {
                out.push_str(&format!(",\"port\":{port}"));
            }
            if let Some(path) = &svc.health_path {
                out.push_str(&format!(",\"health_path\":{}", json_str(path)));
            }
            if svc.port.is_some() {
                out.push_str(&format!(",\"health_timeout_ms\":{}", svc.health_timeout_ms));
                if let Some(expect) = &svc.health_expect {
                    out.push_str(&format!(",\"health_expect\":{}", json_str(expect)));
                }
            }
            if let Some(url) = &svc.url {
                out.push_str(&format!(",\"url\":{}", json_str(url)));
            }
            if let Some(process) = process {
                out.push_str(&format!(",\"process\":{}", json_str(&process)));
            }
            if let Some(code) = exit_code {
                out.push_str(&format!(",\"exit_code\":{code}"));
            }
            if let Some(o) = obs {
                out.push_str(&format!(",\"pane\":{}", json_str(&o.pane_id)));
            }
            if let Some(log_dir) = &cfg.log_dir {
                let path = backend::service_log_path(log_dir, &cfg.session, &svc.name);
                out.push_str(&format!(",\"log\":{}", json_str(&path.to_string_lossy())));
            }
            if let (Some(o), Some(ws)) = (obs, windows.as_ref()) {
                if let Some(started) = ws
                    .iter()
                    .find(|w| w.pane_id == o.pane_id && w.window_id == o.window_id)
                    .and_then(|w| w.started_at_ms)
                {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let uptime = now_ms.saturating_sub(started) / 1000;
                    out.push_str(&format!(
                        ",\"started_at_ms\":{started},\"uptime_secs\":{uptime}"
                    ));
                }
            }
            out.push('}');
        }
        out.push_str("]}");
        println!("{out}");
    } else {
        for (svc, state, _) in rows {
            let (label, process, exit_code) = status_parts(&state);
            let mut line = match (process, exit_code) {
                (Some(process), _) => format!("{:<20} {} [{}]", svc.name, label, process),
                (None, Some(code)) => format!("{:<20} {} [exit {}]", svc.name, label, code),
                _ => format!("{:<20} {}", svc.name, label),
            };
            if let Some(description) = &svc.description {
                line.push_str(&format!(" · {description}"));
            }
            println!("{line}");
        }
    }
    Ok(())
}

struct WaitOutcome {
    state: ServiceState,
    running: bool,
    ready: bool,
    secs: u64,
}

fn wait_for_service(
    cfg: &Config,
    backend: &Backend,
    svc: &config::ServiceCfg,
    timeout: Option<u64>,
) -> Result<WaitOutcome> {
    let secs = timeout.unwrap_or(svc.ready_timeout_secs);
    if secs == 0 {
        anyhow::bail!("timeout must be at least 1 second");
    }
    let deadline = Instant::now() + Duration::from_secs(secs);
    let target = svc.port.map(|port| poller::HealthTarget {
        service: svc.name.clone(),
        port,
        path: svc.health_path.clone(),
        timeout_ms: svc.health_timeout_ms,
        expect: svc.health_expect.clone(),
    });
    loop {
        let panes = backend.poll_panes(&cfg.session)?;
        let obs = panes.iter().find(|p| !p.dead && p.window_name == svc.name);
        let mut state = state::classify(obs);
        if matches!(state, ServiceState::Idle) {
            let path = backend::exit_status_path(backend, &cfg.session, &svc.name);
            if let Some(code) = backend::read_exit_status(&path) {
                state = state::state_from_exit(code);
            }
        }
        let running = matches!(state, ServiceState::Running(_));
        let healthy = running && target.as_ref().map(poller::probe_health).unwrap_or(true);
        if running && healthy {
            return Ok(WaitOutcome {
                state,
                running,
                ready: true,
                secs,
            });
        }
        if Instant::now() >= deadline {
            return Ok(WaitOutcome {
                state,
                running,
                ready: false,
                secs,
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_outcome_json(svc: &config::ServiceCfg, ready: bool) -> String {
    let mut out = String::from("{");
    out.push_str(&format!("\"service\":{},", json_str(&svc.name)));
    out.push_str(&format!("\"ready\":{ready},"));
    if ready {
        out.push_str("\"state\":\"running\",");
        match svc.port {
            Some(port) => out.push_str(&format!("\"port\":{port},")),
            None => out.push_str("\"port\":null,"),
        }
        match &svc.health_path {
            Some(path) => out.push_str(&format!("\"health_path\":{}", json_str(path))),
            None => out.push_str("\"health_path\":null"),
        }
        out.push_str(&format!(",\"health_timeout_ms\":{}", svc.health_timeout_ms));
        if let Some(expect) = &svc.health_expect {
            out.push_str(&format!(",\"health_expect\":{}", json_str(expect)));
        }
    } else {
        out.pop();
    }
    out.push('}');
    out
}

fn cmd_wait(
    cfg: &Config,
    backend: &Backend,
    name: Option<&str>,
    all: bool,
    groups: &[String],
    timeout: Option<u64>,
    json: bool,
) -> Result<()> {
    validate_groups(cfg, groups)?;
    let targets: Vec<&config::ServiceCfg> = if let Some(name) = name {
        vec![find_service(cfg, name)?]
    } else if all {
        config::service_topological_order(&cfg.services)?
    } else if !groups.is_empty() {
        let mut included = HashSet::new();
        for svc in &cfg.services {
            if svc.groups.iter().any(|group| groups.contains(group)) {
                for dep in config::service_plan(&cfg.services, &svc.name)? {
                    included.insert(dep.name.clone());
                }
            }
        }
        config::service_topological_order(&cfg.services)?
            .into_iter()
            .filter(|svc| included.contains(&svc.name))
            .collect()
    } else {
        anyhow::bail!("specify a service name, --all or --group");
    };
    if !backend.has_session(&cfg.session)? {
        anyhow::bail!("supervisor session {:?} is not running", cfg.session);
    }
    let single = name.is_some();
    let mut completed: Vec<String> = Vec::new();
    for svc in targets {
        let outcome = wait_for_service(cfg, backend, svc, timeout)?;
        if outcome.ready {
            if json && !single {
                completed.push(wait_outcome_json(svc, true));
            } else if json {
                println!("{}", wait_outcome_json(svc, true));
            } else {
                println!("{}: ready", svc.name);
            }
            continue;
        }
        if json {
            if single {
                println!("{}", wait_outcome_json(svc, false));
            } else {
                let mut out = String::from("{\"ready\":false,\"failed\":");
                out.push_str(&json_str(&svc.name));
                out.push_str(",\"services\":[");
                out.push_str(&completed.join(","));
                out.push(']');
                out.push('}');
                println!("{out}");
            }
        }
        let label = status_parts(&outcome.state).0;
        if outcome.running {
            anyhow::bail!(
                "service {:?} not healthy within {}s (state {label}, probe failed)",
                svc.name,
                outcome.secs
            );
        }
        anyhow::bail!(
            "service {:?} not ready within {}s (state {label})",
            svc.name,
            outcome.secs
        );
    }
    if json && !single {
        println!("{{\"ready\":true,\"services\":[{}]}}", completed.join(","));
    }
    Ok(())
}

fn cmd_attach(cfg: &Config, backend: &Backend, name: &str) -> Result<()> {
    find_service(cfg, name)?;
    let rec = backend::reconcile(backend, cfg)?;
    for w in &rec.warnings {
        eprintln!("warning: {w}");
    }
    let idx = cfg
        .services
        .iter()
        .position(|s| s.name == name)
        .expect("service name validated");
    let (window_id, _) = rec.ids[idx]
        .clone()
        .ok_or_else(|| anyhow::anyhow!("service {name:?} has no window"))?;
    backend.select_window(&window_id)?;
    backend.resize_window_auto(&window_id)?;
    backend.attach(&cfg.session)
}

fn wait_ready(
    cfg: &Config,
    backend: &Backend,
    svc: &config::ServiceCfg,
    timeout: Option<u64>,
) -> Result<()> {
    let outcome = wait_for_service(cfg, backend, svc, timeout)?;
    if outcome.ready {
        return Ok(());
    }
    let label = status_parts(&outcome.state).0;
    if outcome.running {
        anyhow::bail!(
            "service {:?} not healthy within {}s (state {label}, probe failed)",
            svc.name,
            outcome.secs
        );
    }
    anyhow::bail!(
        "service {:?} not ready within {}s (state {label})",
        svc.name,
        outcome.secs
    );
}

fn cmd_start(
    cfg: &Config,
    backend: &Backend,
    name: &str,
    with_deps: bool,
    wait: bool,
    timeout: Option<u64>,
) -> Result<()> {
    if with_deps {
        let plan = config::service_plan(&cfg.services, name)?;
        let rec = backend::reconcile(backend, cfg)?;
        for w in &rec.warnings {
            eprintln!("warning: {w}");
        }
        for psvc in plan {
            let idx = cfg
                .services
                .iter()
                .position(|s| s.name == psvc.name)
                .expect("plan entries come from services");
            let (_, pane) = rec.ids[idx]
                .clone()
                .ok_or_else(|| anyhow::anyhow!("service {:?} has no window", psvc.name))?;
            if matches!(
                observe_service(backend, cfg, psvc, &pane)?,
                ServiceState::Running(_)
            ) {
                println!("{}: already running", psvc.name);
                if wait {
                    wait_ready(cfg, backend, psvc, timeout)?;
                }
                continue;
            }
            let cwd = psvc.cwd.to_string_lossy();
            backend::start_tracked_service(
                backend,
                &cfg.session,
                &psvc.name,
                &cwd,
                &psvc.cmd,
                &pane,
            )?;
            println!("{}: start sent", psvc.name);
            if wait {
                wait_ready(cfg, backend, psvc, timeout)?;
            }
        }
        return Ok(());
    }
    let svc = find_service(cfg, name)?;
    let rec = backend::reconcile(backend, cfg)?;
    let idx = cfg
        .services
        .iter()
        .position(|s| s.name == name)
        .expect("service name validated");
    let (_, pane) = rec.ids[idx]
        .clone()
        .ok_or_else(|| anyhow::anyhow!("service {name:?} has no window"))?;
    let cwd = svc.cwd.to_string_lossy();
    backend::start_tracked_service(backend, &cfg.session, &svc.name, &cwd, &svc.cmd, &pane)?;
    println!("{}: start sent", svc.name);
    if wait {
        wait_ready(cfg, backend, svc, timeout)?;
    }
    Ok(())
}

fn stop_one(
    cfg: &Config,
    backend: &Backend,
    svc: &config::ServiceCfg,
    ids: Option<&(String, String)>,
) -> Result<()> {
    let (window_id, pane_id) = ids
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("service {:?} has no window", svc.name))?;
    let panes = backend.poll_panes(&cfg.session)?;
    let obs = panes
        .iter()
        .find(|p| p.window_id == window_id && p.pane_id == pane_id)
        .or_else(|| panes.iter().find(|p| !p.dead && p.window_name == svc.name));
    let observed = state::classify(obs);
    let observed = if matches!(observed, ServiceState::Idle | ServiceState::Missing) {
        let fallback = observed;
        let path = backend::exit_status_path(backend, &cfg.session, &svc.name);
        backend::read_exit_status(&path)
            .map(state::state_from_exit)
            .unwrap_or(fallback)
    } else {
        observed
    };
    match observed {
        ServiceState::Running(_) => {
            backend.send_key(&pane_id, "C-c")?;
            println!("{}: stop sent", svc.name);
        }
        ServiceState::Crashed(code) => println!("{}: already stopped (exit {code})", svc.name),
        ServiceState::Missing => {
            anyhow::bail!("service {:?} has no live pane after reconcile", svc.name)
        }
        ServiceState::Idle | ServiceState::Unknown => {
            println!("{}: already idle", svc.name);
        }
    }
    Ok(())
}

fn wait_stopped(
    cfg: &Config,
    backend: &Backend,
    svc: &config::ServiceCfg,
    timeout: Option<u64>,
) -> Result<()> {
    let secs = timeout.unwrap_or_else(|| svc.stop_timeout_secs.clamp(1, 30));
    if secs == 0 {
        anyhow::bail!("timeout must be at least 1 second");
    }
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let panes = backend.poll_panes(&cfg.session)?;
        let obs = panes.iter().find(|p| !p.dead && p.window_name == svc.name);
        let mut state = state::classify(obs);
        if matches!(state, ServiceState::Idle) {
            let path = backend::exit_status_path(backend, &cfg.session, &svc.name);
            if let Some(code) = backend::read_exit_status(&path) {
                state = state::state_from_exit(code);
            }
        }
        if !matches!(state, ServiceState::Running(_)) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("service {:?} did not stop within {}s", svc.name, secs);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn cmd_stop(
    cfg: &Config,
    backend: &Backend,
    name: &str,
    with_dependents: bool,
    wait: bool,
    timeout: Option<u64>,
) -> Result<()> {
    if wait && timeout == Some(0) {
        anyhow::bail!("timeout must be at least 1 second");
    }
    find_service(cfg, name)?;
    let plan = if with_dependents {
        Some(config::service_shutdown_plan(&cfg.services, name)?)
    } else {
        None
    };
    let rec = backend::reconcile(backend, cfg)?;
    for w in &rec.warnings {
        eprintln!("warning: {w}");
    }
    if let Some(plan) = plan {
        for psvc in plan {
            let idx = cfg
                .services
                .iter()
                .position(|s| s.name == psvc.name)
                .expect("plan entries come from services");
            stop_one(cfg, backend, psvc, rec.ids[idx].as_ref())?;
            if wait {
                wait_stopped(cfg, backend, psvc, timeout)?;
            }
        }
        return Ok(());
    }
    let idx = cfg
        .services
        .iter()
        .position(|s| s.name == name)
        .expect("service name validated");
    let svc = &cfg.services[idx];
    stop_one(cfg, backend, svc, rec.ids[idx].as_ref())?;
    if wait {
        wait_stopped(cfg, backend, svc, timeout)?;
    }
    Ok(())
}

fn observe_service(
    backend: &Backend,
    cfg: &Config,
    svc: &config::ServiceCfg,
    pane_id: &str,
) -> Result<ServiceState> {
    let panes = backend.poll_panes(&cfg.session)?;
    let obs = panes
        .iter()
        .find(|p| p.pane_id == pane_id)
        .or_else(|| panes.iter().find(|p| !p.dead && p.window_name == svc.name));
    let observed = state::classify(obs);
    if matches!(observed, ServiceState::Idle | ServiceState::Missing) {
        let path = backend::exit_status_path(backend, &cfg.session, &svc.name);
        Ok(backend::read_exit_status(&path)
            .map(state::state_from_exit)
            .unwrap_or(observed))
    } else {
        Ok(observed)
    }
}

fn cmd_restart(
    cfg: &Config,
    backend: &Backend,
    name: &str,
    wait: bool,
    timeout: Option<u64>,
) -> Result<()> {
    let svc = find_service(cfg, name)?;
    let rec = backend::reconcile(backend, cfg)?;
    for w in &rec.warnings {
        eprintln!("warning: {w}");
    }
    let idx = cfg
        .services
        .iter()
        .position(|s| s.name == name)
        .expect("service name validated");
    let (_, pane_id) = rec.ids[idx]
        .clone()
        .ok_or_else(|| anyhow::anyhow!("service {name:?} has no window"))?;
    let observed = observe_service(backend, cfg, svc, &pane_id)?;
    if matches!(observed, ServiceState::Running(_)) {
        backend.send_key(&pane_id, "C-c")?;
        let timeout = Duration::from_secs(svc.stop_timeout_secs.clamp(1, 30));
        let deadline = Instant::now() + timeout;
        loop {
            let observed = observe_service(backend, cfg, svc, &pane_id)?;
            if !matches!(observed, ServiceState::Running(_)) {
                break;
            }
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "service {name:?} did not stop within {}s",
                    timeout.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let cwd = svc.cwd.to_string_lossy();
    backend::start_tracked_service(backend, &cfg.session, &svc.name, &cwd, &svc.cmd, &pane_id)?;
    println!("{}: restart sent", svc.name);
    if wait {
        wait_ready(cfg, backend, svc, timeout)?;
    }
    Ok(())
}

fn log_backup_path(path: &std::path::Path, n: u32) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{n}"));
    PathBuf::from(os)
}

fn tail_log_bytes(path: &std::path::Path, max_files: u32, limit: usize) -> Result<Vec<u8>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut lines: Vec<Vec<u8>> = Vec::new();
    for n in (1..=max_files).rev() {
        let backup = log_backup_path(path, n);
        if !backup.exists() {
            continue;
        }
        let bytes = std::fs::read(&backup)
            .with_context(|| format!("cannot read log file {}", backup.display()))?;
        lines.extend(
            bytes
                .split_inclusive(|&b| b == b'\n')
                .map(|line| line.to_vec()),
        );
    }
    let current =
        std::fs::read(path).with_context(|| format!("cannot read log file {}", path.display()))?;
    lines.extend(
        current
            .split_inclusive(|&b| b == b'\n')
            .map(|line| line.to_vec()),
    );
    let start = lines.len().saturating_sub(limit);
    Ok(lines[start..].concat())
}

fn filter_log_bytes(bytes: &[u8], pattern: &regex::Regex) -> Vec<u8> {
    let mut out = Vec::new();
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if pattern.is_match(&String::from_utf8_lossy(line)) {
            out.extend_from_slice(line);
        }
    }
    out
}

fn cmd_logs_list(cfg: &Config, json: bool) -> Result<()> {
    let log_dir = cfg.log_dir.as_ref().ok_or_else(|| {
        anyhow::anyhow!("log_dir is not configured; set log_dir in tux.json to enable logs")
    })?;
    if json {
        let mut out = String::from("{\"log_dir\":");
        out.push_str(&json_str(&log_dir.to_string_lossy()));
        out.push_str(",\"logs\":[");
        for (i, svc) in cfg.services.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let path = backend::service_log_path(log_dir, &cfg.session, &svc.name);
            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let exists = path.exists();
            let mut backups = 0u32;
            let mut backup_bytes = 0u64;
            for n in 1..=cfg.log_max_files {
                let backup = log_backup_path(&path, n);
                if let Ok(meta) = std::fs::metadata(&backup) {
                    backups += 1;
                    backup_bytes = backup_bytes.saturating_add(meta.len());
                }
            }
            out.push_str("{\"service\":");
            out.push_str(&json_str(&svc.name));
            out.push_str(",\"path\":");
            out.push_str(&json_str(&path.to_string_lossy()));
            out.push_str(&format!(
                ",\"exists\":{exists},\"bytes\":{bytes},\"backups\":{backups},\"backup_bytes\":{backup_bytes}}}"
            ));
        }
        out.push_str("]}");
        println!("{out}");
    } else {
        for svc in &cfg.services {
            let path = backend::service_log_path(log_dir, &cfg.session, &svc.name);
            if let Ok(meta) = std::fs::metadata(&path) {
                let mut backups = 0u32;
                let mut backup_bytes = 0u64;
                for n in 1..=cfg.log_max_files {
                    if let Ok(bmeta) = std::fs::metadata(log_backup_path(&path, n)) {
                        backups += 1;
                        backup_bytes = backup_bytes.saturating_add(bmeta.len());
                    }
                }
                println!(
                    "{} {} bytes (+{} backups, {} bytes) {}",
                    svc.name,
                    meta.len(),
                    backups,
                    backup_bytes,
                    path.display()
                );
            } else {
                println!("{} missing {}", svc.name, path.display());
            }
        }
    }
    Ok(())
}

struct LogOptions<'a> {
    name: Option<&'a str>,
    list: bool,
    json: bool,
    lines: usize,
    follow: bool,
    grep: Option<&'a str>,
    output: Option<&'a std::path::Path>,
}

fn cmd_logs(cfg: &Config, opts: LogOptions<'_>) -> Result<()> {
    let LogOptions {
        name,
        list,
        json,
        lines,
        follow,
        grep,
        output,
    } = opts;
    if json && !list {
        anyhow::bail!("--json requires --list");
    }
    if list {
        if name.is_some() {
            anyhow::bail!("--list does not take a service name");
        }
        return cmd_logs_list(cfg, json);
    }
    let name = name.ok_or_else(|| anyhow::anyhow!("missing service name (or use --list)"))?;
    find_service(cfg, name)?;
    let log_dir = cfg.log_dir.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "log_dir is not configured; set log_dir in tux.json or use `tux attach {name}`"
        )
    })?;
    let path = backend::service_log_path(log_dir, &cfg.session, name);
    if !path.exists() {
        anyhow::bail!("no log file for {name:?} at {}", path.display());
    }
    let mut initial = tail_log_bytes(&path, cfg.log_max_files, lines)?;
    let re = match grep {
        Some(pattern) => Some(
            regex::Regex::new(pattern)
                .with_context(|| format!("invalid grep pattern {pattern:?}"))?,
        ),
        None => None,
    };
    if let Some(re) = &re {
        initial = filter_log_bytes(&initial, re);
    }
    if let Some(dest) = output {
        std::fs::write(dest, &initial)
            .with_context(|| format!("cannot write {}", dest.display()))?;
        println!("wrote {} bytes to {}", initial.len(), dest.display());
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(&initial)?;
    stdout.flush()?;
    if !follow {
        return Ok(());
    }
    let meta = std::fs::metadata(&path)?;
    let mut current_id = (meta.dev(), meta.ino());
    let mut pos = meta.len();
    let mut pending: Vec<u8> = Vec::new();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let mut file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let id = (meta.dev(), meta.ino());
        if id != current_id || meta.len() < pos {
            current_id = id;
            pos = 0;
            pending.clear();
        }
        if meta.len() <= pos {
            continue;
        }
        if file.seek(SeekFrom::Start(pos)).is_err() {
            continue;
        }
        let mut chunk = Vec::new();
        if file.read_to_end(&mut chunk).is_err() || chunk.is_empty() {
            continue;
        }
        if let Some(re) = &re {
            pending.extend_from_slice(&chunk);
            let mut matched = Vec::new();
            while let Some(nl) = pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = pending.drain(..=nl).collect();
                if re.is_match(&String::from_utf8_lossy(&line)) {
                    matched.extend_from_slice(&line);
                }
            }
            if !matched.is_empty() {
                stdout.write_all(&matched)?;
                stdout.flush()?;
            }
        } else {
            stdout.write_all(&chunk)?;
            stdout.flush()?;
        }
        pos += chunk.len() as u64;
    }
}

fn cmd_workspaces(action: &WorkspacesCmd) -> Result<()> {
    let registry = workspaces::default_registry_path();
    match action {
        WorkspacesCmd::List { json } => {
            let entries = workspaces::registered_entries();
            if *json {
                let mut out = String::from("{\"workspaces\":[");
                for (i, entry) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str("{\"path\":");
                    out.push_str(&json_str(&entry.path.to_string_lossy()));
                    out.push_str(",\"session\":");
                    out.push_str(&json_str(&entry.session));
                    out.push_str(&format!(",\"services\":{}}}", entry.services));
                }
                out.push_str("]}");
                println!("{out}");
            } else if entries.is_empty() {
                println!("no workspaces registered");
            } else {
                for entry in &entries {
                    println!(
                        "{}\t{} services\t{}",
                        entry.session,
                        entry.services,
                        entry.path.display()
                    );
                }
            }
            Ok(())
        }
        WorkspacesCmd::Add { path } => {
            let canon = path
                .canonicalize()
                .with_context(|| format!("workspace config not found: {}", path.display()))?;
            config::load(&canon)?;
            workspaces::register_in(&registry, &canon)?;
            println!("registered {}", canon.display());
            Ok(())
        }
        WorkspacesCmd::Remove { path } => {
            if !workspaces::unregister_in(&registry, path)? {
                let label = path.canonicalize().unwrap_or_else(|_| path.clone());
                anyhow::bail!("workspace not registered: {}", label.display());
            }
            let label = path.canonicalize().unwrap_or_else(|_| path.clone());
            println!("removed {}", label.display());
            Ok(())
        }
        WorkspacesCmd::Prune { json } => {
            let removed = workspaces::prune_in(&registry)?;
            let remaining = workspaces::entries_from(&registry).len();
            if *json {
                let mut out = String::from("{\"removed\":[");
                for (i, line) in removed.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&json_str(line));
                }
                out.push_str(&format!("],\"remaining\":{remaining}}}"));
                println!("{out}");
            } else {
                println!("pruned {} stale workspace(s)", removed.len());
            }
            Ok(())
        }
    }
}

fn cmd_init(path: &std::path::Path, force: bool, session: &str) -> Result<()> {
    if !(1..=64).contains(&session.len())
        || !session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        anyhow::bail!("session must be 1-64 chars of [A-Za-z0-9_-], got {session:?}");
    }
    if path.exists() && !force {
        anyhow::bail!(
            "{} already exists (pass --force to overwrite)",
            path.display()
        );
    }
    let body = serde_json::json!({
        "session": session,
        "services": [
            {
                "name": "app",
                "cmd": "echo hello from tux",
                "autostart": false
            }
        ]
    });
    let text = serde_json::to_string_pretty(&body)? + "\n";
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))?;
    if let Err(err) = config::load(path) {
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    println!("created {} (session {session})", path.display());
    Ok(())
}

fn cmd_config_fmt(path: &std::path::Path, check: bool) -> Result<()> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("{}:{}:{}: {}", path.display(), e.line(), e.column(), e))?;
    let formatted = serde_json::to_string_pretty(&value)? + "\n";
    if check {
        if text == formatted {
            println!("formatted {}", path.display());
            return Ok(());
        }
        anyhow::bail!("{} is not formatted (run `tux config fmt`)", path.display());
    }
    std::fs::write(path, formatted).with_context(|| format!("cannot write {}", path.display()))?;
    println!("formatted {}", path.display());
    Ok(())
}

fn masked_env(env: &[(String, String)], secrets: bool) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (key, value) in env {
        let value = if secrets {
            value.clone()
        } else {
            "***".to_string()
        };
        map.insert(key.clone(), serde_json::Value::String(value));
    }
    serde_json::Value::Object(map)
}

fn resolved_profile_services<'a>(cfg: &'a Config, targets: &[String]) -> Vec<&'a str> {
    cfg.services
        .iter()
        .filter(|svc| {
            targets
                .iter()
                .any(|t| t == &svc.name || svc.groups.contains(t))
        })
        .map(|svc| svc.name.as_str())
        .collect()
}

fn cmd_profiles(cfg: &Config, json: bool) -> Result<()> {
    if json {
        let mut profiles = Vec::new();
        for (name, targets) in &cfg.profiles {
            let services = resolved_profile_services(cfg, targets);
            profiles.push(serde_json::json!({
                "name": name,
                "targets": targets,
                "services": services,
            }));
        }
        let body = serde_json::json!({
            "profiles": profiles,
            "default_profile": cfg.default_profile,
        });
        println!("{}", serde_json::to_string(&body)?);
    } else if cfg.profiles.is_empty() {
        println!("no profiles configured");
    } else {
        if let Some(default) = &cfg.default_profile {
            println!("default_profile: {default}");
        }
        for (name, targets) in &cfg.profiles {
            let services = resolved_profile_services(cfg, targets);
            let default = if cfg.default_profile.as_deref() == Some(name.as_str()) {
                " (default)"
            } else {
                ""
            };
            println!(
                "{name}{default}: targets {} -> services {}",
                targets.join(", "),
                if services.is_empty() {
                    "(none)".to_string()
                } else {
                    services.join(", ")
                }
            );
        }
    }
    Ok(())
}

fn cmd_config_show(
    path: &std::path::Path,
    profile: Option<&str>,
    json: bool,
    secrets: bool,
    service: Option<&str>,
    task: Option<&str>,
) -> Result<()> {
    let mut cfg = config::load(path)?;
    cfg.apply_effective_profile(profile)?;
    if let Some(name) = service {
        if !cfg.services.iter().any(|svc| svc.name == name) {
            anyhow::bail!("unknown service {name:?}");
        }
    }
    if let Some(name) = task {
        if !cfg.tasks.iter().any(|t| t.name == name) {
            anyhow::bail!("unknown task {name:?}");
        }
    }
    if let Some(name) = service {
        cfg.services.retain(|svc| svc.name == name);
        cfg.tasks.clear();
    } else if let Some(name) = task {
        cfg.tasks.retain(|t| t.name == name);
        cfg.services.clear();
    }
    if json {
        let services: Vec<serde_json::Value> = cfg
            .services
            .iter()
            .map(|svc| {
                let mut value = serde_json::json!({
                    "name": svc.name,
                    "cmd": svc.cmd,
                    "cwd": svc.cwd.to_string_lossy(),
                    "autostart": svc.autostart,
                    "stop_timeout_secs": svc.stop_timeout_secs,
                    "env": masked_env(&svc.env, secrets),
                    "shell": svc.shell,
                    "groups": svc.groups,
                    "depends_on": svc.depends_on,
                    "port": svc.port,
                    "url": svc.url,
                    "restart": svc.restart.label(),
                    "restart_delay_ms": svc.restart_delay_ms,
                    "restart_max": svc.restart_max,
                    "restart_reset_secs": svc.restart_reset_secs,
                    "health_path": svc.health_path,
                    "health_timeout_ms": svc.health_timeout_ms,
                    "health_expect": svc.health_expect,
                    "wait_for_ready": svc.wait_for_ready,
                    "ready_timeout_secs": svc.ready_timeout_secs,
                });
                if let Some(description) = &svc.description {
                    value["description"] = serde_json::Value::String(description.clone());
                }
                value
            })
            .collect();
        let tasks: Vec<serde_json::Value> = cfg
            .tasks
            .iter()
            .map(|task| {
                let mut value = serde_json::json!({
                    "name": task.name,
                    "cmd": task.cmd,
                    "cwd": task.cwd.to_string_lossy(),
                    "depends_on": task.depends_on,
                    "timeout_secs": task.timeout_secs,
                    "retries": task.retries,
                    "env": masked_env(&task.env, secrets),
                });
                if let Some(description) = &task.description {
                    value["description"] = serde_json::Value::String(description.clone());
                }
                value
            })
            .collect();
        let severity: Vec<serde_json::Value> = cfg
            .severity
            .iter()
            .map(|rule| {
                let level = match rule.level {
                    config::SeverityLevel::Error => "error",
                    config::SeverityLevel::Warn => "warn",
                    config::SeverityLevel::Info => "info",
                };
                serde_json::json!({ "level": level, "pattern": rule.pattern })
            })
            .collect();
        let keymap: serde_json::Map<String, serde_json::Value> = cfg
            .keymap
            .bindings()
            .iter()
            .map(|(action, binding)| (action.clone(), serde_json::Value::String(binding.token())))
            .collect();
        let body = serde_json::json!({
            "path": cfg.path.to_string_lossy(),
            "session": cfg.session,
            "socket": cfg.socket,
            "detach_key": cfg.detach_key,
            "stop_timeout_secs": cfg.stop_timeout_secs,
            "preview_lines": cfg.preview_lines,
            "log_dir": cfg.log_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
            "log_max_bytes": cfg.log_max_bytes,
            "log_max_files": cfg.log_max_files,
            "theme": cfg.theme.label(),
            "theme_overrides": cfg.theme_overrides.map,
            "severity": severity,
            "notify": cfg.notify,
            "profiles": cfg.profiles,
            "default_profile": cfg.default_profile,
            "active_profile": cfg.active_profile,
            "keymap": keymap,
            "services": services,
            "tasks": tasks,
        });
        println!("{}", serde_json::to_string(&body)?);
    } else {
        println!("path: {}", cfg.path.display());
        println!("session: {}", cfg.session);
        println!("socket: {}", cfg.socket.as_deref().unwrap_or("(default)"));
        println!("detach_key: {}", cfg.detach_key);
        println!("stop_timeout_secs: {}", cfg.stop_timeout_secs);
        println!("preview_lines: {}", cfg.preview_lines);
        println!(
            "log_dir: {}",
            cfg.log_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(none)".into())
        );
        println!("log_max_bytes: {}", cfg.log_max_bytes);
        println!("log_max_files: {}", cfg.log_max_files);
        println!("theme: {}", cfg.theme.label());
        println!("notify: {}", cfg.notify);
        println!(
            "default_profile: {}",
            cfg.default_profile.as_deref().unwrap_or("(none)")
        );
        println!(
            "active_profile: {}",
            cfg.active_profile.as_deref().unwrap_or("(none)")
        );
        println!(
            "profiles: {}",
            if cfg.profiles.is_empty() {
                "(none)".to_string()
            } else {
                cfg.profiles.keys().cloned().collect::<Vec<_>>().join(", ")
            }
        );
        println!("severity: {} rules", cfg.severity.len());
        println!("keymap: {} bindings", cfg.keymap.bindings().len());
        if cfg.services.is_empty() {
            println!("services: (none)");
        } else {
            println!("services:");
            for svc in &cfg.services {
                println!("  - name: {}", svc.name);
                if let Some(description) = &svc.description {
                    println!("    description: {description}");
                }
                println!("    cmd: {}", svc.cmd);
                println!("    cwd: {}", svc.cwd.display());
                println!("    autostart: {}", svc.autostart);
                println!("    stop_timeout_secs: {}", svc.stop_timeout_secs);
                if !svc.groups.is_empty() {
                    println!("    groups: {}", svc.groups.join(", "));
                }
                if !svc.depends_on.is_empty() {
                    println!("    depends_on: {}", svc.depends_on.join(", "));
                }
                if let Some(port) = svc.port {
                    println!("    port: {port}");
                }
                if let Some(path) = &svc.health_path {
                    println!("    health_path: {path}");
                }
                println!("    health_timeout_ms: {}", svc.health_timeout_ms);
                if let Some(expect) = &svc.health_expect {
                    println!("    health_expect: {expect}");
                }
                println!(
                    "    env:{}",
                    if svc.env.is_empty() { " (none)" } else { "" }
                );
                for (key, value) in &svc.env {
                    let shown = if secrets { value.as_str() } else { "***" };
                    println!("      {key}={shown}");
                }
            }
        }
        if cfg.tasks.is_empty() {
            println!("tasks: (none)");
        } else {
            println!("tasks:");
            for task in &cfg.tasks {
                println!("  - name: {}", task.name);
                if let Some(description) = &task.description {
                    println!("    description: {description}");
                }
                println!("    cmd: {}", task.cmd);
                println!("    cwd: {}", task.cwd.display());
                if let Some(secs) = task.timeout_secs {
                    println!("    timeout_secs: {secs}");
                }
                if task.retries > 0 {
                    println!("    retries: {}", task.retries);
                }
                if !task.env.is_empty() {
                    println!("    env:");
                    for (key, value) in &task.env {
                        let shown = if secrets { value.as_str() } else { "***" };
                        println!("      {key}={shown}");
                    }
                }
            }
        }
    }
    Ok(())
}

fn cmd_snapshot(cfg: &Config, action: &SnapshotCmd) -> Result<()> {
    let path = snapshot::path_for(&cfg.path);
    match action {
        SnapshotCmd::Show { json } => {
            let snap = snapshot::load(&path);
            if *json {
                let value = match &snap {
                    Some(s) => serde_json::to_value(s)?,
                    None => serde_json::Value::Null,
                };
                let body = serde_json::json!({
                    "path": path.to_string_lossy(),
                    "snapshot": value,
                });
                println!("{}", serde_json::to_string(&body)?);
            } else {
                println!("path: {}", path.display());
                match snap {
                    None => println!("no snapshot"),
                    Some(s) => {
                        println!("workspace: {}", s.workspace);
                        println!("selected: {}", s.selected);
                        println!("focus: {}", s.focus);
                        println!("profile: {}", s.profile);
                        println!("theme: {}", s.theme);
                        println!("filter: {}", s.filter);
                        println!("search: {}", s.search);
                        println!("zoom: {}", s.zoom);
                        println!("split: {}", s.split);
                        println!("split_neighbor: {}", s.split_neighbor);
                        println!("wrap: {}", s.wrap);
                        println!("overview_filter: {}", s.overview_filter);
                        println!("overview_sort: {}", s.overview_sort);
                        println!("task_selected: {}", s.task_selected);
                        println!("log_filter: {}", s.log_filter);
                        for (name, line) in &s.scroll {
                            println!("scroll.{name}: {line}");
                        }
                    }
                }
            }
            Ok(())
        }
        SnapshotCmd::Reset => match std::fs::remove_file(&path) {
            Ok(()) => {
                println!("removed snapshot {}", path.display());
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("no snapshot at {}", path.display());
                Ok(())
            }
            Err(e) => Err(e).with_context(|| format!("cannot remove {}", path.display())),
        },
    }
}

fn cmd_config_validate(path: &std::path::Path, profile: Option<&str>, json: bool) -> Result<()> {
    let outcome = (|| -> Result<Config> {
        let mut cfg = config::load(path)?;
        cfg.apply_effective_profile(profile)?;
        Ok(cfg)
    })();
    match outcome {
        Ok(cfg) => {
            if json {
                println!(
                    "{{\"ok\":true,\"path\":{},\"session\":{},\"services\":{},\"tasks\":{},\"profiles\":{},\"profile\":{}}}",
                    json_str(&path.to_string_lossy()),
                    json_str(&cfg.session),
                    cfg.services.len(),
                    cfg.tasks.len(),
                    cfg.profiles.len(),
                    match &cfg.active_profile {
                        Some(p) => json_str(p),
                        None => "null".to_string(),
                    }
                );
            } else {
                println!(
                    "ok {} · session {} · {} services · {} tasks",
                    path.display(),
                    cfg.session,
                    cfg.services.len(),
                    cfg.tasks.len()
                );
            }
            Ok(())
        }
        Err(e) => {
            let error = format!("{e:#}");
            if json {
                println!("{{\"ok\":false,\"error\":{}}}", json_str(&error));
            }
            Err(e)
        }
    }
}

struct DoctorCheck {
    name: String,
    status: &'static str,
    detail: String,
}

fn cmd_doctor(cfg: &Config, backend: &Backend, json: bool, strict: bool) -> Result<()> {
    let mut checks = Vec::new();
    let mut push = |name: &str, status: &'static str, detail: String| {
        checks.push(DoctorCheck {
            name: name.to_string(),
            status,
            detail,
        });
    };
    push(
        "config",
        "ok",
        format!(
            "{} · session {} · {} services",
            cfg.path.display(),
            cfg.session,
            cfg.services.len()
        ),
    );
    match backend.has_session(&cfg.session) {
        Ok(true) => push(
            "supervisor",
            "ok",
            format!("session {} is running", cfg.session),
        ),
        Ok(false) => push(
            "supervisor",
            "warn",
            format!("session {} is not running (run `tux up`)", cfg.session),
        ),
        Err(e) => push("supervisor", "warn", format!("cannot check session: {e}")),
    }
    if let Ok(Some(warning)) = backend.version_warning() {
        push("version", "warn", warning);
    }
    match &cfg.log_dir {
        None => push("log_dir", "warn", "not configured".into()),
        Some(path) => match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => push("log_dir", "ok", path.display().to_string()),
            Ok(_) => push(
                "log_dir",
                "error",
                format!("{} is not a directory", path.display()),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => push(
                "log_dir",
                "warn",
                format!("{} does not exist yet", path.display()),
            ),
            Err(e) => push(
                "log_dir",
                "error",
                format!("cannot inspect {}: {e}", path.display()),
            ),
        },
    }
    let workspaces_count = workspaces::registered_entries().len();
    push("workspaces", "ok", format!("{workspaces_count} registered"));
    for (port, names) in config::port_conflicts(&cfg.services) {
        push(
            "ports",
            "error",
            format!("duplicate port {port}: {}", names.join(", ")),
        );
    }
    for svc in &cfg.services {
        if svc.cwd.is_dir() {
            push(
                &format!("service {}.cwd", svc.name),
                "ok",
                svc.cwd.display().to_string(),
            );
        } else {
            push(
                &format!("service {}.cwd", svc.name),
                "error",
                format!("missing directory {}", svc.cwd.display()),
            );
        }
        if let Some(port) = svc.port {
            let target = poller::HealthTarget {
                service: svc.name.clone(),
                port,
                path: svc.health_path.clone(),
                timeout_ms: svc.health_timeout_ms,
                expect: svc.health_expect.clone(),
            };
            let reachable = poller::probe_health(&target);
            let check_name = format!("service {}.health", svc.name);
            let detail = match &svc.health_path {
                Some(path) => format!("GET {path} on port {port}"),
                None => format!("tcp port {port}"),
            };
            if reachable {
                push(&check_name, "ok", format!("{detail} reachable"));
            } else {
                push(&check_name, "warn", format!("{detail} unreachable"));
            }
        }
    }
    let mut task_error = None;
    for task in &cfg.tasks {
        if let Err(e) = config::task_plan(&cfg.tasks, &task.name) {
            task_error = Some(format!("task {}: {e}", task.name));
            break;
        }
    }
    match task_error {
        Some(err) => push("tasks", "error", err),
        None => push(
            "tasks",
            "ok",
            format!("{} configured; plans resolve", cfg.tasks.len()),
        ),
    }
    let ok = checks
        .iter()
        .all(|c| c.status != "error" && !(strict && c.status == "warn"));
    let ok_count = checks.iter().filter(|c| c.status == "ok").count();
    let errors = checks.iter().filter(|c| c.status == "error").count();
    let warnings = checks.iter().filter(|c| c.status == "warn").count();
    if json {
        let mut out = String::from("{\"ok\":");
        out.push_str(if ok { "true" } else { "false" });
        out.push_str(",\"summary\":{\"ok\":");
        out.push_str(&ok_count.to_string());
        out.push_str(",\"warn\":");
        out.push_str(&warnings.to_string());
        out.push_str(",\"error\":");
        out.push_str(&errors.to_string());
        out.push_str("},\"checks\":[");
        for (i, check) in checks.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            out.push_str(&json_str(&check.name));
            out.push_str(",\"status\":");
            out.push_str(&json_str(check.status));
            out.push_str(",\"detail\":");
            out.push_str(&json_str(&check.detail));
            out.push('}');
        }
        out.push_str("]}");
        println!("{out}");
    } else {
        for check in &checks {
            println!("{:<5} {:<24} {}", check.status, check.name, check.detail);
        }
    }
    if !ok {
        if strict && warnings > 0 {
            anyhow::bail!("doctor --strict found {errors} error(s) and {warnings} warning(s)");
        }
        anyhow::bail!("doctor found {errors} error(s)");
    }
    Ok(())
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn local_keymap() -> Keymap {
    let Ok(cwd) = std::env::current_dir() else {
        return Keymap::default();
    };
    let Ok(path) = config::discover(&cwd) else {
        return Keymap::default();
    };
    config::load(&path)
        .map(|cfg| cfg.keymap)
        .unwrap_or_default()
}

fn keymap_for_entry(entry: Option<&WorkspaceEntry>) -> Keymap {
    entry
        .and_then(|e| config::load(&e.path).ok())
        .map(|cfg| cfg.keymap)
        .unwrap_or_else(local_keymap)
}

fn pick_workspace(entries: &[WorkspaceEntry]) -> Result<Option<PathBuf>> {
    install_panic_hook();
    let mut terminal = setup_terminal()?;
    let mut selected = 0usize;
    let mut keymap = keymap_for_entry(entries.first());
    let mut dirty = true;
    let res = (|| -> Result<Option<PathBuf>> {
        loop {
            if dirty {
                terminal.draw(|f| ui::render_workspace_picker(f, entries, selected))?;
                dirty = false;
            }
            if !event::poll(Duration::from_millis(50))? {
                continue;
            }
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    let alt = key.modifiers.contains(KeyModifiers::ALT);
                    let last = entries.len().saturating_sub(1);
                    let prev_selected = selected;
                    match key.code {
                        KeyCode::Esc => return Ok(None),
                        KeyCode::Char('c') if ctrl && !alt => return Ok(None),
                        KeyCode::Char(c)
                            if !ctrl && !alt && (c == keymap.quit() || c == keymap.workspace()) =>
                        {
                            return Ok(None);
                        }
                        KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                            selected = selected.saturating_sub(1);
                            dirty = true;
                        }
                        KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                            selected = (selected + 1).min(last);
                            dirty = true;
                        }
                        KeyCode::PageUp if !ctrl && !alt => {
                            selected = selected.saturating_sub(10);
                            dirty = true;
                        }
                        KeyCode::PageDown if !ctrl && !alt => {
                            selected = (selected + 10).min(last);
                            dirty = true;
                        }
                        KeyCode::Home if !ctrl && !alt => {
                            selected = 0;
                            dirty = true;
                        }
                        KeyCode::End if !ctrl && !alt => {
                            selected = last;
                            dirty = true;
                        }
                        KeyCode::Enter if !ctrl && !alt => {
                            if let Some(entry) = entries.get(selected) {
                                return Ok(Some(entry.path.clone()));
                            }
                        }
                        _ => {}
                    }
                    if selected != prev_selected {
                        keymap = keymap_for_entry(entries.get(selected));
                    }
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
    })();
    let _ = teardown_terminal(&mut terminal);
    res
}

fn reap_child(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

fn open_url(url: &str) -> Result<()> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let child = Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start {program}"))?;
    reap_child(child);
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn spawn_task(task: &config::TaskCfg) -> Result<()> {
    let child = Command::new("sh")
        .arg("-c")
        .arg(&task.cmd)
        .current_dir(&task.cwd)
        .envs(task.env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start task {} in {}", task.name, task.cwd.display()))?;
    reap_child(child);
    Ok(())
}

enum TaskEvent {
    Output(String, String),
}

fn spawn_task_captured(
    task: &config::TaskCfg,
    tx: Sender<TaskEvent>,
) -> Result<(Child, Vec<std::thread::JoinHandle<()>>)> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(&task.cmd)
        .current_dir(&task.cwd)
        .envs(task.env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command
        .spawn()
        .with_context(|| format!("cannot start task {} in {}", task.name, task.cwd.display()))?;
    let name = task.name.clone();
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        let tx = tx.clone();
        let name = name.clone();
        readers.push(std::thread::spawn(move || {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                let _ = tx.send(TaskEvent::Output(name.clone(), line));
            }
        }));
    }
    if let Some(err) = child.stderr.take() {
        let tx = tx;
        let name = name.clone();
        readers.push(std::thread::spawn(move || {
            let reader = BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                let _ = tx.send(TaskEvent::Output(name.clone(), line));
            }
        }));
    }
    Ok((child, readers))
}

struct RunningTask {
    name: String,
    task: config::TaskCfg,
    attempt: u32,
    child: Child,
    readers: Vec<std::thread::JoinHandle<()>>,
    cancelled: bool,
    timed_out: bool,
    timeout_secs: Option<u64>,
    started: Instant,
    exit_code: Option<i32>,
}

fn kill_task_tree(child: &mut Child) {
    let pid = child.id() as i32;
    if pid > 0 {
        let pgid = unsafe { libc::getpgid(pid) };
        if pgid == pid {
            let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
    let _ = child.kill();
}

fn start_captured_task(
    app: &mut App,
    task_children: &mut Vec<RunningTask>,
    task_tx: &Sender<TaskEvent>,
    task: &config::TaskCfg,
) -> bool {
    start_captured_task_attempt(app, task_children, task_tx, task, 1)
}

fn start_captured_task_attempt(
    app: &mut App,
    task_children: &mut Vec<RunningTask>,
    task_tx: &Sender<TaskEvent>,
    task: &config::TaskCfg,
    attempt: u32,
) -> bool {
    match spawn_task_captured(task, task_tx.clone()) {
        Ok((child, readers)) => {
            task_children.push(RunningTask {
                name: task.name.clone(),
                task: task.clone(),
                attempt,
                child,
                readers,
                cancelled: false,
                timed_out: false,
                timeout_secs: task.timeout_secs,
                started: Instant::now(),
                exit_code: None,
            });
            app.task_started(task);
            true
        }
        Err(e) => {
            app.task_failed(task, e.to_string());
            false
        }
    }
}

fn send_notification(title: &str, body: &str) -> Result<()> {
    let child = Command::new("notify-send")
        .args(["-a", "tux", title, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(child) => {
            reap_child(child);
            Ok(())
        }
        Err(_) => write_osc_notification(title, body),
    }
}

fn sanitize_osc_text(text: &str) -> String {
    text.chars()
        .filter(|c| *c != '\x1b' && *c != '\x07' && !c.is_control())
        .collect()
}

/// OSC 9 (iTerm2/WezTerm/VS Code) or OSC 777 (urxvt/kitty-compatible)
/// notification fallback for terminals without a desktop notifier.
fn osc_notification_sequence(title: &str, body: &str) -> String {
    let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let term = std::env::var("TERM").unwrap_or_default();
    osc_sequence_for(&program, &term, title, body)
}

fn osc_sequence_for(program: &str, term: &str, title: &str, body: &str) -> String {
    let t = sanitize_osc_text(title);
    let b = sanitize_osc_text(body);
    let is_osc9 = matches!(program, "iTerm.app" | "WezTerm" | "vscode")
        || term.contains("wezterm")
        || term.contains("iterm");
    if is_osc9 {
        format!("\x1b]9;{t}: {b}\x07")
    } else {
        format!("\x1b]777;notify;{t};{b}\x07")
    }
}

fn write_osc_notification(title: &str, body: &str) -> Result<()> {
    let seq = osc_notification_sequence(title, body);
    let mut out = io::stdout().lock();
    out.write_all(seq.as_bytes())?;
    out.flush()?;
    Ok(())
}

fn write_osc52(text: &str) -> Result<()> {
    let seq = format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
    let mut out = io::stdout().lock();
    out.write_all(seq.as_bytes())?;
    out.flush()?;
    Ok(())
}

fn setup_terminal() -> Result<Term> {
    enable_raw_mode()?;
    let result = (|| -> Result<Term> {
        let mut out = io::stdout();
        execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        let backend = CrosstermBackend::new(out);
        Terminal::new(backend).context("failed to create terminal")
    })();
    match result {
        Ok(term) => Ok(term),
        Err(e) => {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                DisableBracketedPaste,
                LeaveAlternateScreen,
                DisableMouseCapture
            );
            Err(e)
        }
    }
}

fn teardown_terminal(terminal: &mut Term) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    Ok(())
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            DisableMouseCapture
        );
        prev(info);
    }));
}

fn cmd_tui(cfg: &Config, backend: Backend) -> Result<Option<PathBuf>> {
    let mut initial_msgs: Vec<String> = Vec::new();
    if let Some(w) = backend.version_warning()? {
        initial_msgs.push(w);
    }
    let rec = backend::reconcile(&backend, cfg)?;
    initial_msgs.extend(rec.warnings.iter().cloned());
    for (i, svc) in cfg.services.iter().enumerate() {
        if rec.created[i] && svc.autostart {
            if let Some((_, pane)) = &rec.ids[i] {
                let cwd = svc.cwd.to_string_lossy();
                if let Err(e) = backend::start_tracked_service(
                    &backend,
                    &cfg.session,
                    &svc.name,
                    &cwd,
                    &svc.cmd,
                    pane,
                ) {
                    initial_msgs.push(format!("autostart {} failed: {e}", svc.name));
                }
            }
        }
    }
    let (tx_cmd, rx_cmd) = mpsc::channel::<PollCmd>();
    let (tx_msg, rx_msg) = mpsc::channel::<PollMsg>();
    let poller_handle = poller::spawn(
        backend.clone(),
        cfg.session.clone(),
        cfg.preview_lines,
        rx_cmd,
        tx_msg,
    );

    install_panic_hook();
    let mut terminal = setup_terminal()?;
    let res = run_tui_loop(
        &mut terminal,
        cfg,
        backend.clone(),
        rec.ids,
        tx_cmd,
        rx_msg,
        initial_msgs,
    );
    let _ = teardown_terminal(&mut terminal);
    poller_handle.join().ok();
    res
}

#[allow(clippy::too_many_arguments)]
fn run_tui_loop(
    terminal: &mut Term,
    cfg: &Config,
    backend: Backend,
    ids: Vec<Option<(String, String)>>,
    tx_cmd: Sender<PollCmd>,
    rx_msg: mpsc::Receiver<PollMsg>,
    initial_msgs: Vec<String>,
) -> Result<Option<PathBuf>> {
    let first_msg = initial_msgs.first().cloned();
    let mut app = App::new(cfg, ids, backend, tx_cmd.clone(), first_msg);
    for msg in initial_msgs.into_iter().skip(1) {
        app.queue_msg(msg);
    }
    let size = terminal.size()?;
    app.set_terminal_size(size.width, size.height);
    app.request_capture_for_selected();
    app.dirty = true;
    let (task_tx, task_rx) = mpsc::channel::<TaskEvent>();
    let mut task_children: Vec<RunningTask> = Vec::new();
    let mut pending_tasks: VecDeque<config::TaskCfg> = VecDeque::new();
    let mut plan_current: Option<String> = None;
    let mut plan_target: Option<String> = None;

    loop {
        if event::poll(Duration::from_millis(50))? {
            handle_terminal_event(&mut app, event::read()?, Instant::now());
        }
        let now = Instant::now();
        while let Ok(msg) = rx_msg.try_recv() {
            app.apply(msg, now);
        }
        while let Ok(TaskEvent::Output(name, line)) = task_rx.try_recv() {
            app.task_output(&name, line);
        }
        if let Some(name) = app.task_cancel_request.take() {
            let mut found = false;
            for task in task_children.iter_mut() {
                if task.name == name && task.exit_code.is_none() {
                    kill_task_tree(&mut task.child);
                    task.cancelled = true;
                    found = true;
                }
            }
            if found {
                app.set_msg(format!("cancelling task: {name}"));
            } else {
                app.set_msg(format!("task {name} is not running"));
            }
            app.dirty = true;
        }
        if let Some(task) = app.task_request.take() {
            let plan = app.task_run_plan(&task.name);
            let plan = if plan.is_empty() {
                vec![task.clone()]
            } else {
                plan
            };
            if plan_current.is_some() {
                app.set_msg("a task plan is already running");
            } else if let Some(running) = plan.iter().find(|t| {
                task_children
                    .iter()
                    .any(|c| c.name == t.name && c.exit_code.is_none())
            }) {
                app.set_msg(format!("task {} is already running", running.name));
            } else if plan.len() == 1 {
                start_captured_task(&mut app, &mut task_children, &task_tx, &plan[0]);
            } else {
                let mut iter = plan.into_iter();
                let first = iter.next().expect("plan non-empty");
                let rest: VecDeque<config::TaskCfg> = iter.collect();
                let target = rest
                    .back()
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| task.name.clone());
                plan_target = Some(target);
                plan_current = Some(first.name.clone());
                pending_tasks = rest;
                if !start_captured_task(&mut app, &mut task_children, &task_tx, &first) {
                    pending_tasks.clear();
                    plan_current = None;
                    plan_target = None;
                }
            }
            app.dirty = true;
        }
        let mut finished: Vec<usize> = Vec::new();
        for (idx, task) in task_children.iter_mut().enumerate() {
            if task.exit_code.is_none() {
                if task
                    .timeout_secs
                    .is_some_and(|secs| task.started.elapsed() >= Duration::from_secs(secs))
                {
                    kill_task_tree(&mut task.child);
                    task.timed_out = true;
                }
                if let Ok(Some(status)) = task.child.try_wait() {
                    task.exit_code = Some(status.code().unwrap_or(128));
                }
            }
            if task.exit_code.is_some() && task.readers.iter().all(|h| h.is_finished()) {
                finished.push(idx);
            }
        }
        for idx in finished.into_iter().rev() {
            let task = task_children.remove(idx);
            for reader in task.readers {
                let _ = reader.join();
            }
            while let Ok(TaskEvent::Output(name, line)) = task_rx.try_recv() {
                app.task_output(&name, line);
            }
            let code = task.exit_code.unwrap_or(128);
            let failed = task.timed_out || (!task.cancelled && code != 0);
            let retrying = failed && !task.cancelled && task.attempt <= task.task.retries;
            if task.timed_out {
                app.task_timed_out(&task.name, task.timeout_secs.unwrap_or_default());
            } else {
                app.task_finished(&task.name, code, task.cancelled);
            }
            if retrying {
                let attempt = task.attempt + 1;
                let total = task.task.retries + 1;
                if start_captured_task_attempt(
                    &mut app,
                    &mut task_children,
                    &task_tx,
                    &task.task,
                    attempt,
                ) {
                    app.set_msg(format!(
                        "task {} retrying (attempt {attempt}/{total})",
                        task.name
                    ));
                }
                continue;
            }
            if plan_current.as_deref() == Some(task.name.as_str()) {
                let ok = !task.cancelled && !task.timed_out && code == 0;
                if ok {
                    if let Some(next) = pending_tasks.pop_front() {
                        let target = plan_target.clone().unwrap_or_else(|| next.name.clone());
                        plan_current = Some(next.name.clone());
                        if !start_captured_task(&mut app, &mut task_children, &task_tx, &next) {
                            pending_tasks.clear();
                            plan_current = None;
                            plan_target = None;
                            if next.name != target {
                                if let Some(target_task) =
                                    app.tasks.iter().find(|t| t.name == target).cloned()
                                {
                                    app.task_failed(
                                        &target_task,
                                        format!("task {} could not start", next.name),
                                    );
                                }
                            }
                        }
                    } else {
                        plan_current = None;
                        plan_target = None;
                    }
                } else {
                    let failed = task.name.clone();
                    let target = plan_target.take().or_else(|| plan_current.take());
                    pending_tasks.clear();
                    plan_current = None;
                    if let Some(target) = target {
                        if target != failed {
                            if let Some(target_task) =
                                app.tasks.iter().find(|t| t.name == target).cloned()
                            {
                                let reason = if task.timed_out {
                                    "timed out"
                                } else if task.cancelled {
                                    "cancelled"
                                } else {
                                    "failed"
                                };
                                app.task_failed(
                                    &target_task,
                                    format!("dependency {failed} {reason}"),
                                );
                            }
                        }
                    }
                }
            }
        }
        app.tick(now);
        if let Some(request) = app.edit_request.take() {
            handle_external_edit(terminal, &mut app, &tx_cmd, request)?;
        }
        if let Some(path) = app.workspace_request.take() {
            let _ = tx_cmd.send(PollCmd::Shutdown);
            return Ok(Some(path));
        }
        if app.dirty {
            terminal.draw(|f| ui::render(f, &app))?;
            app.dirty = false;
        }
        if let Some(text) = app.copy_request.take() {
            write_osc52(&text)?;
        }
        if let Some(url) = app.open_request.take() {
            if let Err(e) = open_url(&url) {
                app.set_msg(format!("open failed: {e}"));
                app.dirty = true;
            }
        }
        if let Some((title, body)) = app.notify_request.take() {
            if let Err(e) = send_notification(&title, &body) {
                app.set_msg(format!("notification failed: {e}"));
                app.dirty = true;
            }
        }
        if app.quit {
            let _ = tx_cmd.send(PollCmd::Shutdown);
            break;
        }
    }
    let _ = tx_cmd.send(PollCmd::Shutdown);
    Ok(None)
}

fn handle_external_edit(
    terminal: &mut Term,
    app: &mut App,
    tx_cmd: &Sender<PollCmd>,
    request: EditRequest,
) -> Result<()> {
    let session = match request {
        EditRequest::Open(target) => match external_editor::prepare(target, &app.config_path) {
            Ok(session) => session,
            Err(e) => {
                app.set_msg(format!("edit failed: {e}"));
                app.dirty = true;
                return Ok(());
            }
        },
        EditRequest::Retry(session) => session,
    };
    let (ack_tx, ack_rx) = mpsc::channel();
    let _ = tx_cmd.send(PollCmd::Pause(ack_tx));
    let _ = ack_rx.recv_timeout(Duration::from_millis(500));
    let teardown = teardown_terminal(terminal);
    let edit_result = match teardown {
        Ok(()) => external_editor::run_editor(&session.temp_path),
        Err(e) => Err(e.context("failed to suspend terminal")),
    };
    let restore = setup_terminal().and_then(|new_term| {
        *terminal = new_term;
        let size = terminal.size()?;
        app.set_terminal_size(size.width, size.height);
        Ok(())
    });
    let _ = tx_cmd.send(PollCmd::Resume);
    if let Err(e) = restore {
        drop(session);
        return Err(e).context("failed to restore terminal after editor");
    }
    app.dirty = true;
    match edit_result {
        Ok(()) => {
            let ctx = ValidationContext {
                active_profile: app.active_profile.clone(),
                session: Some(app.session.clone()),
                socket: app.backend.socket.clone(),
            };
            let outcome = external_editor::finish(session, &ctx);
            app.apply_external_edit(outcome);
        }
        Err(e) => {
            let error = e.to_string();
            app.edit_failure = Some(EditFailure {
                session,
                error: error.clone(),
            });
            app.set_msg(format!("editor failed: {error} · e retry · d discard"));
            app.dirty = true;
        }
    }
    Ok(())
}

fn handle_terminal_event(app: &mut App, ev: Event, now: Instant) {
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key, now),
        Event::Mouse(m) => app.handle_mouse(m),
        Event::Resize(w, h) => app.set_terminal_size(w, h),
        Event::Paste(text) => app.handle_paste(text),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use std::path::PathBuf;
    use std::process::Command;
    use tux::app::Focus;
    use tux::config::ServiceCfg;

    #[test]
    fn cli_parses_down_all_flag() {
        let cli = Cli::try_parse_from(["tux", "down", "--all"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Down { all: true, .. })));
        let cli = Cli::try_parse_from(["tux", "down"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Down { all: false, .. })));
    }

    fn test_app() -> App {
        let svc = |name: &str| ServiceCfg {
            name: name.into(),
            cwd: PathBuf::from("/tmp"),
            cmd: "npm run dev".into(),
            description: None,
            autostart: false,
            stop_timeout_secs: 15,
            env: Vec::new(),
            shell: None,
            groups: Vec::new(),
            depends_on: Vec::new(),
            port: None,
            url: None,
            restart: crate::config::RestartPolicy::No,
            restart_delay_ms: 1000,
            restart_max: 5,
            restart_reset_secs: 30,
            health_path: None,
            health_timeout_ms: crate::config::DEFAULT_HEALTH_TIMEOUT_MS,
            health_expect: None,
            wait_for_ready: false,
            ready_timeout_secs: 30,
        };
        let cfg = Config {
            path: PathBuf::new(),
            session: "s".into(),
            socket: Some("tux-main-test-no-server".into()),
            detach_key: "C-q".into(),
            stop_timeout_secs: 15,
            preview_lines: 500,
            log_dir: None,
            log_max_bytes: 0,
            log_max_files: 3,
            theme: Default::default(),
            theme_overrides: Default::default(),
            severity: Vec::new(),
            notify: false,
            profiles: Default::default(),
            default_profile: None,
            keymap: Default::default(),
            active_profile: None,
            services: vec![svc("alpha"), svc("beta")],
            tasks: Vec::new(),
        };
        let (tx, _rx) = mpsc::channel();
        App::new(
            &cfg,
            vec![None, None],
            Backend::new(cfg.socket.clone()),
            tx,
            None,
        )
    }

    #[test]
    fn spawn_task_runs_command_in_configured_cwd() {
        let dir = std::env::temp_dir().join(format!("tux-task-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let task = config::TaskCfg {
            name: "marker".into(),
            cmd: "printf '%s' \"$TUX_TASK_GREETING\" > marker.txt".into(),
            description: None,
            cwd: dir.clone(),
            depends_on: Vec::new(),
            timeout_secs: None,
            env: vec![("TUX_TASK_GREETING".into(), "ok".into())],
            retries: 0,
        };
        spawn_task(&task).unwrap();
        let marker = dir.join("marker.txt");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_parses_task_subcommands() {
        let cli = Cli::try_parse_from(["tux", "task", "list", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Task {
                action: TaskCmd::List { json: true }
            })
        ));
        let cli = Cli::try_parse_from(["tux", "task", "run", "migrate"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Task {
                action: TaskCmd::Run { ref name, dry_run: false, json: false }
            }) if name == "migrate"
        ));
        let cli =
            Cli::try_parse_from(["tux", "task", "run", "migrate", "--dry-run", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Task {
                action: TaskCmd::Run { ref name, dry_run: true, json: true }
            }) if name == "migrate"
        ));
        assert!(Cli::try_parse_from(["tux", "task", "run", "migrate", "--json"]).is_err());
    }

    #[test]
    fn cli_parses_dependency_orchestration_flags() {
        let cli = Cli::try_parse_from(["tux", "plan", "api", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Plan { ref name, json: true }) if name == "api"
        ));
        let cli = Cli::try_parse_from(["tux", "up", "--only", "api"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Up { only: Some(ref n), .. }) if n == "api"));
        let cli =
            Cli::try_parse_from(["tux", "up", "--group", "backend", "--group", "ops"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Up {
                only: None,
                ref group,
                wait: false,
                timeout: None
            }) if group == &["backend", "ops"]
        ));
        let cli = Cli::try_parse_from([
            "tux",
            "up",
            "--group",
            "backend",
            "--wait",
            "--timeout",
            "15",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Up {
                only: None,
                ref group,
                wait: true,
                timeout: Some(15)
            }) if group == &["backend"]
        ));
        assert!(Cli::try_parse_from(["tux", "up", "--only", "api", "--group", "backend"]).is_err());
        assert!(Cli::try_parse_from(["tux", "up", "--timeout", "5"]).is_err());
        let cli = Cli::try_parse_from(["tux", "status", "--group", "backend", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Status {
                json: true,
                ref group,
                ..
            }) if group == &["backend"]
        ));
        let cli = Cli::try_parse_from([
            "tux", "status", "--state", "running", "--state", "crashed", "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Status {
                json: true,
                group: _,
                ref state,
                ..
            }) if state == &["running", "crashed"]
        ));
        let cli =
            Cli::try_parse_from(["tux", "dependents", "db", "--transitive", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Dependents {
                ref name,
                transitive: true,
                json: true
            }) if name == "db"
        ));
        let cli = Cli::try_parse_from(["tux", "dependents", "db"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Dependents {
                ref name,
                transitive: false,
                json: false
            }) if name == "db"
        ));
        let cli = Cli::try_parse_from(["tux", "env", "api", "--json", "--keys"]).unwrap();
        assert!(
            matches!(cli.cmd, Some(Cmd::Env { ref name, json: true, keys: true, all: false, .. }) if name.as_deref() == Some("api"))
        );
        let cli = Cli::try_parse_from(["tux", "groups", "--json"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Groups { json: true })));
        let cli = Cli::try_parse_from(["tux", "ports", "--json"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Ports { json: true })));
        let cli = Cli::try_parse_from(["tux", "graph", "--format", "dot"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Graph { ref format }) if format == "dot"));
        let cli = Cli::try_parse_from(["tux", "graph"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Graph { ref format }) if format == "text"));
        let cli = Cli::try_parse_from([
            "tux",
            "start",
            "api",
            "--with-deps",
            "--wait",
            "--timeout",
            "4",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Start {
                ref name,
                with_deps: true,
                wait: true,
                timeout: Some(4)
            }) if name == "api"
        ));
        assert!(Cli::try_parse_from(["tux", "start", "api", "--timeout", "4"]).is_err());
        let cli = Cli::try_parse_from(["tux", "stop", "db", "--with-dependents"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Stop { ref name, with_dependents: true, .. }) if name == "db"
        ));
        let cli = Cli::try_parse_from(["tux", "start", "api"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Start {
                ref name,
                with_deps: false,
                wait: false,
                timeout: None
            }) if name == "api"
        ));
        let cli =
            Cli::try_parse_from(["tux", "restart", "api", "--wait", "--timeout", "9"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Restart {
                ref name,
                wait: true,
                timeout: Some(9)
            }) if name == "api"
        ));
        assert!(Cli::try_parse_from(["tux", "restart", "api", "--timeout", "9"]).is_err());
        let cli = Cli::try_parse_from(["tux", "wait", "api", "--timeout", "7", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Wait {
                ref name,
                all: false,
                group: _,
                timeout: Some(7),
                json: true
            }) if name.as_deref() == Some("api")
        ));
        let cli = Cli::try_parse_from(["tux", "wait", "api"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Wait {
                ref name,
                all: false,
                group: _,
                timeout: None,
                json: false
            }) if name.as_deref() == Some("api")
        ));
        let cli = Cli::try_parse_from(["tux", "wait", "--all", "--timeout", "3"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Wait {
                name: None,
                all: true,
                timeout: Some(3),
                ..
            })
        ));
        let cli = Cli::try_parse_from(["tux", "wait", "--group", "backend", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Wait {
                name: None,
                all: false,
                ref group,
                json: true,
                ..
            }) if group == &["backend"]
        ));
        assert!(Cli::try_parse_from(["tux", "wait", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["tux", "wait", "api", "--all"]).is_err());
        assert!(Cli::try_parse_from(["tux", "wait"]).is_ok());
    }

    #[test]
    fn cli_parses_restart_logs_and_doctor() {
        let cli = Cli::try_parse_from(["tux", "restart", "api"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Restart {
                ref name,
                wait: false,
                timeout: None
            }) if name == "api"
        ));
        let cli = Cli::try_parse_from(["tux", "logs", "api", "--lines", "25", "--follow"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Logs { ref name, lines: 25, follow: true, .. }) if name.as_deref() == Some("api")
        ));
        let cli = Cli::try_parse_from(["tux", "logs", "api"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Logs { ref name, lines: 100, follow: false, .. }) if name.as_deref() == Some("api")
        ));
        let cli = Cli::try_parse_from(["tux", "logs", "--list", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Logs {
                name: None,
                list: true,
                json: true,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["tux", "logs", "--list", "api"]).is_err());
        let cli = Cli::try_parse_from([
            "tux", "logs", "api", "--lines", "5", "--grep", "err", "--output", "out.log",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Logs {
                ref grep,
                ref output,
                ..
            }) if grep.as_deref() == Some("err")
                && output.as_deref() == Some(std::path::Path::new("out.log"))
        ));
        let cli = Cli::try_parse_from(["tux", "logs", "api", "--follow", "--grep", "err"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Logs {
                ref name,
                follow: true,
                ref grep,
                ..
            }) if name.as_deref() == Some("api") && grep.as_deref() == Some("err")
        ));
        assert!(Cli::try_parse_from(["tux", "logs", "api", "--follow", "--output", "x"]).is_err());
        let cli = Cli::try_parse_from(["tux", "doctor", "--json", "--strict"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Doctor {
                json: true,
                strict: true
            })
        ));
        let cli = Cli::try_parse_from(["tux", "doctor", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Doctor {
                json: true,
                strict: false
            })
        ));
        let cli = Cli::try_parse_from(["tux", "profiles", "--json"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Profiles { json: true })));
        let cli = Cli::try_parse_from(["tux", "snapshot", "show", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Snapshot {
                action: SnapshotCmd::Show { json: true }
            })
        ));
        let cli = Cli::try_parse_from(["tux", "snapshot", "reset"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Snapshot {
                action: SnapshotCmd::Reset
            })
        ));
        let cli = Cli::try_parse_from(["tux", "config", "show", "--json", "--secrets"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Config {
                action: ConfigCmd::Show {
                    json: true,
                    secrets: true,
                    service: None,
                    task: None
                }
            })
        ));
        let cli = Cli::try_parse_from(["tux", "config", "validate", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Config {
                action: ConfigCmd::Validate { json: true }
            })
        ));
        let cli = Cli::try_parse_from(["tux", "config", "fmt", "--check"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Config {
                action: ConfigCmd::Fmt { check: true }
            })
        ));
        let cli = Cli::try_parse_from([
            "tux",
            "init",
            "demo.json",
            "--force",
            "--session",
            "starter",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Init { ref path, force: true, ref session })
                if path.as_deref() == Some(std::path::Path::new("demo.json"))
                    && session == "starter"
        ));
        let cli = Cli::try_parse_from(["tux", "workspaces", "list", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Workspaces {
                action: WorkspacesCmd::List { json: true }
            })
        ));
        let cli = Cli::try_parse_from(["tux", "workspaces", "add", "demo.json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Workspaces {
                action: WorkspacesCmd::Add { path }
            }) if path.as_path() == std::path::Path::new("demo.json")
        ));
        let cli = Cli::try_parse_from(["tux", "workspaces", "remove", "demo.json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Workspaces {
                action: WorkspacesCmd::Remove { path }
            }) if path.as_path() == std::path::Path::new("demo.json")
        ));
        let cli = Cli::try_parse_from(["tux", "workspaces", "prune", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Workspaces {
                action: WorkspacesCmd::Prune { json: true }
            })
        ));
    }

    #[test]
    fn tail_log_bytes_spans_rotated_backups_and_handles_limits() {
        let dir = std::env::temp_dir().join(format!("tux-log-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("api.log");
        std::fs::write(dir.join("api.log.1"), "one\ntwo\n").unwrap();
        std::fs::write(&path, "three\nfour\n").unwrap();
        assert_eq!(tail_log_bytes(&path, 3, 3).unwrap(), b"two\nthree\nfour\n");
        assert_eq!(
            tail_log_bytes(&path, 3, 10).unwrap(),
            b"one\ntwo\nthree\nfour\n"
        );
        assert_eq!(tail_log_bytes(&path, 3, 0).unwrap(), b"");
        assert_eq!(tail_log_bytes(&path, 3, 1).unwrap(), b"four\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn captured_task_streams_output_and_kill_tree_reaps_children() {
        let dir = std::env::temp_dir().join(format!(
            "tux-task-capture-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let task = config::TaskCfg {
            name: "stream".into(),
            cmd: "echo out-line; echo err-line >&2; sleep 30".into(),
            description: None,
            cwd: dir.clone(),
            depends_on: Vec::new(),
            timeout_secs: None,
            env: Vec::new(),
            retries: 0,
        };
        let (tx, rx) = mpsc::channel();
        let (mut child, readers) = spawn_task_captured(&task, tx).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut lines: Vec<String> = Vec::new();
        while lines.len() < 2 && Instant::now() < deadline {
            if let Ok(TaskEvent::Output(name, line)) = rx.recv_timeout(Duration::from_millis(100)) {
                assert_eq!(name, "stream");
                lines.push(line);
            }
        }
        assert!(lines.iter().any(|l| l == "out-line"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "err-line"), "{lines:?}");

        kill_task_tree(&mut child);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut status = None;
        while status.is_none() && Instant::now() < deadline {
            status = child.try_wait().unwrap();
            if status.is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(status.is_some(), "killed task child did not exit");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !readers.iter().all(|h| h.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            readers.iter().all(|h| h.is_finished()),
            "task output readers stayed open after process-tree kill"
        );
        for reader in readers {
            reader.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_task_reports_missing_cwd() {
        let dir = std::env::temp_dir().join(format!(
            "tux-task-missing-{}-{}",
            std::process::id(),
            "does-not-exist"
        ));
        let task = config::TaskCfg {
            name: "bad".into(),
            cmd: "true".into(),
            description: None,
            cwd: dir,
            depends_on: Vec::new(),
            timeout_secs: None,
            env: Vec::new(),
            retries: 0,
        };
        assert!(spawn_task(&task).is_err());
    }

    #[test]
    fn osc_notifications_pick_sequence_and_sanitize() {
        assert_eq!(
            osc_sequence_for("WezTerm", "xterm-256color", "tux", "alpha crashed"),
            "\x1b]9;tux: alpha crashed\x07"
        );
        assert_eq!(
            osc_sequence_for("", "xterm-256color", "tux\x07", "line\nnext\x1b"),
            "\x1b]777;notify;tux;linenext\x07"
        );
    }

    #[test]
    fn base64_encodes_clipboard_payloads() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello\nworld"), "aGVsbG8Kd29ybGQ=");
    }

    #[test]
    fn json_string_escapes_control_and_quotes() {
        assert_eq!(json_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
    }

    #[test]
    fn terminal_event_dispatch_ignores_release_and_repeat_keys() {
        let mut app = test_app();
        let now = Instant::now();
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            handle_terminal_event(
                &mut app,
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char('j'),
                    KeyModifiers::NONE,
                    kind,
                )),
                now,
            );
            assert_eq!(app.selected, 0, "{kind:?} must not move selection");
        }
        handle_terminal_event(
            &mut app,
            Event::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
            now,
        );
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn terminal_event_dispatch_routes_mouse_resize_and_ignores_other_events() {
        let mut app = test_app();
        app.set_terminal_size(80, 24);
        let now = Instant::now();
        handle_terminal_event(
            &mut app,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            now,
        );
        assert_eq!(app.selected, 0);
        assert_eq!(app.focus, Focus::Sidebar);

        handle_terminal_event(&mut app, Event::Resize(40, 10), now);
        assert_eq!(app.term_size, (40, 10));

        let before = app.term_size;
        handle_terminal_event(&mut app, Event::FocusGained, now);
        assert_eq!(app.term_size, before);
        assert_eq!(app.selected, 0);
    }

    #[test]
    #[ignore = "run by panic_hook_restores_terminal_in_child_process"]
    fn panic_hook_restores_terminal_child() {
        if std::env::var("TUX_PANIC_HOOK_CHILD").as_deref() != Ok("1") {
            return;
        }
        install_panic_hook();
        panic!("forced child panic");
    }

    #[test]
    fn panic_hook_restores_terminal_in_child_process() {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "--exact",
                "tests::panic_hook_restores_terminal_child",
                "--ignored",
                "--nocapture",
            ])
            .env("TUX_PANIC_HOOK_CHILD", "1")
            .output()
            .unwrap();
        assert!(!out.status.success(), "child test should panic");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let escaped = stdout.escape_debug().to_string();
        assert!(
            stdout.contains("\x1b[?1049l"),
            "panic hook did not leave alternate screen: {escaped}"
        );
        assert!(
            stdout.contains("\x1b[?100") && stdout.contains('l'),
            "panic hook did not disable mouse capture: {escaped}"
        );
    }
}
