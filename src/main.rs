#![allow(unused)]

mod config;
mod logging;
mod schedule_display;
mod scheduler;
mod sqlite_logger;
mod supervisor;
mod task_executor;
mod watchdog;

mod alerts;
mod edit;
mod pid_file;
mod reload;

mod utils;

use crate::alerts::AlertConfig;
use crate::config::cron::parse_crontab_file;
use crate::config::file::ConfigFile;
use crate::config::loader::ConfigLoader;
use crate::config::logging::LoggingConfig;
use crate::pid_file::{PidFile, DEFAULT_PID_FILE};
use crate::reload::ReloadOptions;
use crate::schedule_display::ScheduleDisplay;
use crate::scheduler::Scheduler;
use crate::sqlite_logger::SqliteLogger;
use crate::task_executor::TaskExecutor;
use crate::utils::format_duration;
use anyhow::anyhow;
use clap::{Parser, Subcommand};
use config::validation::{validate_config, ValidationResult};
use edit::{default_editor, edit_config, EditOutcome};
use log::{debug, error, info, warn, LevelFilter};
use std::io::{stdout, Write};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// Path to the config file
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Load extra tasks from system crontab files: /etc/crontab, /etc/cron.d/*, and
    /// scripts in /etc/cron.hourly/, /etc/cron.daily/, /etc/cron.weekly/, /etc/cron.monthly/.
    /// Allows using cron-rs as a drop-in cron replacement.
    /// Applies to: run, validate, execute-task, show-schedule.
    #[arg(long, global = true)]
    cron_compat: bool,

    /// Path to the PID file written by `run` and read by `reload`
    #[arg(long, global = true, default_value = DEFAULT_PID_FILE)]
    pid_file: PathBuf,

    #[command(subcommand)]
    cmd: ArgCmd,
}

#[derive(Debug, Clone, Subcommand)]
enum ArgCmd {
    /// Run the tasks defined in the config file
    Run,
    /// Validate the config and tell the running scheduler (found via the PID file) to reload it
    Reload {
        /// Max seconds to wait for the scheduler's log output after reloading (0 to not wait)
        #[arg(long, short, default_value_t = 2)]
        wait: u64,
        /// Send the reload signal even if the config file has errors
        #[arg(long)]
        force: bool,
    },
    /// Open the config file in $VISUAL/$EDITOR and validate it before saving (like `crontab -e`)
    Edit {
        /// Don't reload the running scheduler after saving
        #[arg(long)]
        no_reload: bool,
    },
    /// Validate the config file
    Validate {
        /// Path to the config file to validate
        path: Option<PathBuf>,
    },
    /// Execute a specific task immediately
    ExecuteTask {
        /// Name of the task to execute
        task_name: String,
        /// Path to the config file (optional)
        #[arg(long, short)]
        config: Option<PathBuf>,
    },
    /// Show the schedule for all tasks
    ShowSchedule {
        /// Path to the config file (optional)
        #[arg(long, short)]
        config: Option<PathBuf>,
    },
    /// Write the default config file in ./default_config.yml
    GenerateConfig {
        /// Path to the file to write
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Look up the current user's crontab file and generate an equivalent config file
    GenerateFromCrontab {
        /// Path to the crontab file to read
        #[arg(long, short = 'f')]
        crontab_file: Option<PathBuf>,

        /// Path to the file to write
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let cron_compat = args.cron_compat;

    match args.cmd {
        ArgCmd::Run => {
            let loader = ConfigLoader::new(get_config_path(args.config)?, cron_compat);
            cmd_run(loader, &args.pid_file)?;
        }
        ArgCmd::Reload { wait, force } => {
            let pid = pid_file::read_pid(&args.pid_file)?;
            if !pid_file::is_cron_rs_process(pid) {
                let name = pid_file::process_name(pid);
                return Err(match name {
                    Some(name) => anyhow!(
                        "PID {} from {} belongs to '{}', not cron-rs (stale PID file?)",
                        pid,
                        args.pid_file.display(),
                        name
                    ),
                    None => anyhow!(
                        "No process with PID {} (from {}) is running. Is cron-rs running?",
                        pid,
                        args.pid_file.display()
                    ),
                });
            }

            let loader = daemon_config_loader(pid, args.config, cron_compat)?;
            let opts = ReloadOptions { wait, force };
            if !reload::cmd_reload(pid, &loader, &opts)? {
                std::process::exit(1);
            }
        }
        ArgCmd::Edit { no_reload } => {
            let path = args
                .config
                .unwrap_or_else(|| get_config_path(None).unwrap_or_else(|_| default_user_config_path()));
            let mut stdin = std::io::stdin().lock();
            match edit_config(&path, cron_compat, &default_editor(), &mut stdin)? {
                EditOutcome::Saved { valid } => {
                    println!("Saved {}", path.display());
                    if !no_reload && !reload_after_edit(&path, valid, cron_compat, &args.pid_file)? {
                        std::process::exit(1);
                    }
                }
                EditOutcome::Unchanged => println!("No changes made to {}", path.display()),
                EditOutcome::Discarded => {
                    println!("Changes discarded");
                    std::process::exit(1);
                }
                EditOutcome::Aborted => {
                    println!("Aborted");
                    std::process::exit(1);
                }
            }
        }
        ArgCmd::Validate { path } => {
            let path = path.map(Ok).unwrap_or_else(|| get_config_path(args.config))?;
            let loader = ConfigLoader::new(path, cron_compat);
            cmd_validate_config_file(loader)?;
        }
        ArgCmd::ExecuteTask { task_name, config } => {
            let config_path = config.map(Ok).unwrap_or_else(|| get_config_path(args.config))?;
            let loader = ConfigLoader::new(config_path, cron_compat);
            cmd_execute_task(loader, task_name)?;
        }
        ArgCmd::ShowSchedule { config } => {
            let config_path = config.map(Ok).unwrap_or_else(|| get_config_path(args.config))?;
            let loader = ConfigLoader::new(config_path, cron_compat);
            cmd_show_schedule(loader)?;
        }
        ArgCmd::GenerateConfig { output } => {
            if cron_compat {
                eprintln!("warning: --cron-compat has no effect on generate-config");
            }
            cmd_generate_default_config(output)?;
        }
        ArgCmd::GenerateFromCrontab { output, crontab_file } => {
            if cron_compat {
                eprintln!("warning: --cron-compat has no effect on generate-from-crontab");
            }
            cmd_generate_config_from_crontab(output, crontab_file)?;
        }
    }

    Ok(())
}

/// Reloads the running scheduler after `edit` saved `path`, if the scheduler uses that file.
/// Returns Ok(false) if the reload failed.
fn reload_after_edit(path: &PathBuf, valid: bool, cron_compat: bool, pid_file: &PathBuf) -> anyhow::Result<bool> {
    let pid = match pid_file::read_pid(pid_file) {
        Ok(pid) if pid_file::is_cron_rs_process(pid) => pid,
        _ => return Ok(true), // No scheduler running, nothing to reload
    };

    let loader = daemon_config_loader(pid, None, cron_compat)?;
    let same_file = match (std::fs::canonicalize(path), std::fs::canonicalize(&loader.path)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same_file {
        println!(
            "The running scheduler (PID {}) uses {}, not reloading",
            pid,
            loader.path.display()
        );
        return Ok(true);
    }
    if !valid {
        eprintln!("Not reloading the running scheduler because the config is invalid");
        return Ok(false);
    }

    let opts = ReloadOptions { wait: 2, force: false };
    match reload::cmd_reload(pid, &loader, &opts) {
        Ok(ok) => Ok(ok),
        Err(e) => {
            eprintln!("Config saved, but reloading the scheduler failed: {:#}", e);
            Ok(false)
        }
    }
}

fn cmd_run(loader: ConfigLoader, pid_file: &PathBuf) -> anyhow::Result<()> {
    let config = loader.load()?;
    logging::setup_logging(&config.logging)?;

    info!("Starting cron-rs with config file: {}", loader.path.display());

    // Removed on drop, when the scheduler exits
    let _pid_file = match PidFile::create(pid_file) {
        Ok(f) => Some(f),
        Err(e) => {
            warn!("{:#}. `cron-rs reload` will not be able to find this process", e);
            None
        }
    };

    Scheduler::new(config, loader).run();

    info!("Exiting");
    Ok(())
}

fn cmd_execute_task(loader: ConfigLoader, task_name: String) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let config = loader.load()?;

        // Find the task
        let task = config
            .tasks
            .iter()
            .find(|t| t.name == task_name)
            .ok_or_else(|| anyhow!("Task '{}' not found", task_name))?;

        // Initialize SQLite logger if configured
        let sqlite_logger = if let Some(sqlite_config) = &config.logging.sqlite {
            if sqlite_config.enabled {
                match SqliteLogger::new(sqlite_config.clone()).await {
                    Ok(logger) => Some(logger),
                    Err(e) => {
                        eprintln!("Warning: Failed to initialize SQLite logger: {}", e);
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        // Create task executor
        let executor = TaskExecutor::new(config.alerts, sqlite_logger);

        // Execute the task
        println!("Executing task '{}'...", task_name);
        match executor.execute_task(task).await {
            Ok(result) => {
                println!("Task '{}' completed:", task_name);
                println!("  Status: {}", if result.success { "Success" } else { "Failed" });
                println!("  Exit code: {}", result.exit_code);
                println!("  Duration: {}", format_duration(result.duration));
                println!("  PID: {}", result.pid);

                if !result.stdout.is_empty() {
                    println!("  Stdout: {}", result.stdout.trim());
                }
                if !result.stderr.is_empty() {
                    println!("  Stderr: {}", result.stderr.trim());
                }
            }
            Err(e) => {
                eprintln!("Failed to execute task '{}': {}", task_name, e);
                std::process::exit(1);
            }
        }

        Ok(())
    })
}

fn cmd_show_schedule(loader: ConfigLoader) -> anyhow::Result<()> {
    let config = loader.load()?;
    println!("{}", ScheduleDisplay::display_schedules(&config));
    Ok(())
}

fn cmd_validate_config_file(loader: ConfigLoader) -> anyhow::Result<()> {
    env_logger::Builder::new()
        .filter_level(LevelFilter::Info)
        .format_timestamp(None)
        .format_level(true)
        .format_target(false)
        .format_indent(None)
        .format_module_path(false)
        .format_file(false)
        .format_line_number(false)
        .init();

    let config_file = loader.load_file()?;
    let results = validate_config(&config_file);

    for msg in &results {
        match msg {
            ValidationResult::Error(m) => error!("{}", m),
            ValidationResult::Warning(m) => warn!("{}", m),
        }
    }

    if results.is_empty() {
        info!("Config file is valid");
    }
    Ok(())
}

fn cmd_generate_config_from_crontab(path: Option<PathBuf>, crontab_file: Option<PathBuf>) -> anyhow::Result<()> {
    let crontab = if let Some(crontab_file) = crontab_file {
        std::fs::read_to_string(crontab_file).map_err(|e| anyhow::anyhow!("Failed to read crontab: {}", e))?
    } else {
        let output = std::process::Command::new("crontab")
            .arg("-l")
            .output()
            .map_err(|e| anyhow::anyhow!("Failed to read crontab: {}", e))?;

        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "Failed to read crontab: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        String::from_utf8(output.stdout)?
    };

    let tasks = parse_crontab_file(&crontab)?;
    let config = ConfigFile {
        logging: Some(LoggingConfig { ..Default::default() }),
        alerts: Some(AlertConfig { ..Default::default() }),
        tasks,
        ..Default::default()
    };

    let config_file_contents = serde_yml::to_string(&config)?;
    print_config_file(config_file_contents.as_bytes(), &path)?;
    Ok(())
}

fn cmd_generate_default_config(path: Option<PathBuf>) -> anyhow::Result<()> {
    print_config_file(include_bytes!("config/default_config.yml"), &path)?;
    Ok(())
}

fn print_config_file(contents: &[u8], path: &Option<PathBuf>) -> anyhow::Result<()> {
    match path {
        Some(path) => {
            if path.exists() {
                if !path.is_file() {
                    return Err(anyhow::anyhow!("Path {} is not a file", path.to_string_lossy()));
                }
                if path.metadata()?.permissions().readonly() {
                    return Err(anyhow::anyhow!("File {} is not writable", path.to_string_lossy()));
                }
            } else if let Some(parent) = path.parent() {
                if !parent.is_dir() || parent.metadata()?.permissions().readonly() {
                    return Err(anyhow::anyhow!(
                        "Directory {} is not writable",
                        parent.to_string_lossy(),
                    ));
                }
            }

            std::fs::write(&path, contents).expect("Unable to write file");
            println!("Generated config file at {}", path.to_string_lossy());
        }
        None => {
            stdout().lock().write_all(contents).expect("Unable to write file");
        }
    }
    Ok(())
}

/// $XDG_CONFIG_HOME/cron-rs/config.yml, or ~/.config/cron-rs/config.yml
fn default_user_config_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_CONFIG_HOME") {
        PathBuf::from(format!("{}/cron-rs/config.yml", dir))
    } else if let Ok(dir) = std::env::var("HOME") {
        PathBuf::from(format!("{}/.config/cron-rs/config.yml", dir))
    } else {
        PathBuf::from("./config.yml")
    }
}

fn get_config_path(mut config_path: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if config_path.is_none() {
        if std::fs::exists("./config.yml")? {
            config_path = Some(PathBuf::from("./config.yml"));
        }
    }

    if config_path.is_none() {
        let config_location = default_user_config_path();
        if std::fs::exists(&config_location)? {
            config_path = Some(config_location);
        }
    }

    if config_path.is_none() && std::fs::exists("/etc/cron-rs.yml")? {
        config_path = Some(PathBuf::from("/etc/cron-rs.yml"));
    }

    config_path.ok_or_else(|| anyhow!("No config file found. Please specify a config file with --config"))
}

/// Builds the loader for the config file used by the running scheduler `pid`.
/// An explicit `--config` wins; otherwise the daemon's own command line (/proc/<pid>/cmdline)
/// is inspected so we validate the same file it will reload.
fn daemon_config_loader(pid: u32, cli_config: Option<PathBuf>, cli_cron_compat: bool) -> anyhow::Result<ConfigLoader> {
    let daemon_args = std::fs::read(format!("/proc/{}/cmdline", pid)).ok().and_then(|raw| {
        let argv = raw
            .split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).to_string());
        Args::try_parse_from(argv).ok()
    });

    let daemon_cron_compat = daemon_args.as_ref().is_some_and(|a| a.cron_compat);
    let daemon_config = daemon_args.and_then(|a| a.config).map(|path| {
        if path.is_relative() {
            match std::fs::read_link(format!("/proc/{}/cwd", pid)) {
                Ok(cwd) => cwd.join(path),
                Err(_) => path,
            }
        } else {
            path
        }
    });

    let path = match cli_config.or(daemon_config) {
        Some(path) => path,
        None => get_config_path(None)?,
    };
    Ok(ConfigLoader::new(path, cli_cron_compat || daemon_cron_compat))
}
