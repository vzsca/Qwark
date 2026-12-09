use std::{
    env,
    error::Error,
    io::{self, BufRead, IsTerminal},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use qwark_core::{
    api,
    backup::BackupManager,
    manager::ComponentManager,
    model_manager::ModelManager,
    permission_store::PermissionStore,
    process_lock::AppProcessLock,
    registry::Registry,
    runtime_config::RuntimeConfig,
    storage::{AppPaths, AppStorage},
};

enum CliCommand {
    Serve,
    Help,
    Version,
    Components(ComponentsCommand),
    Models(ModelsCommand),
    Backup(BackupCommand),
}

enum BackupCommand {
    Help,
    List,
    Create,
    Verify(String),
    Restore(String),
    ExportEncrypted {
        backup_id: String,
        destination: String,
    },
    ImportEncrypted {
        source: String,
    },
}

enum ModelsCommand {
    Help,
    List,
    Import {
        source: String,
        name: String,
        license: Option<String>,
    },
    Remove(String),
}

enum ComponentsCommand {
    Help,
    List,
    Install(String),
    Uninstall(String),
    Order,
}

fn is_help(value: &str) -> bool {
    matches!(value, "--help" | "-h" | "help")
}

fn parse_args(args: &[String]) -> Result<CliCommand, String> {
    let invalid = |message: &str, usage: &str| format!("{message}\nUsage: {usage}");

    match args.first().map(String::as_str) {
        None => Ok(CliCommand::Serve),
        Some("--help" | "-h" | "help") if args.len() == 1 => Ok(CliCommand::Help),
        Some("--help" | "-h" | "help") => Err("help does not accept additional arguments".into()),
        Some("--version" | "-V" | "version") if args.len() == 1 => Ok(CliCommand::Version),
        Some("--version" | "-V" | "version") => {
            Err("version does not accept additional arguments".into())
        }
        Some("models") => {
            let Some(subcommand) = args.get(1).map(String::as_str) else {
                return Ok(CliCommand::Models(ModelsCommand::Help));
            };
            if is_help(subcommand) {
                return if args.len() == 2 {
                    Ok(CliCommand::Models(ModelsCommand::Help))
                } else {
                    Err("models help does not accept additional arguments".into())
                };
            }

            let command = match subcommand {
                "list" if args.len() == 2 => ModelsCommand::List,
                "list" if args.len() == 3 && is_help(&args[2]) => ModelsCommand::Help,
                "remove" if args.len() == 3 && is_help(&args[2]) => ModelsCommand::Help,
                "remove" if args.len() == 3 => ModelsCommand::Remove(args[2].clone()),
                "import" if args.len() == 3 && is_help(&args[2]) => ModelsCommand::Help,
                "import" if args.len() == 4 => ModelsCommand::Import {
                    source: args[2].clone(),
                    name: args[3].clone(),
                    license: None,
                },
                "import" if args.len() == 6 && args[4] == "--license" => ModelsCommand::Import {
                    source: args[2].clone(),
                    name: args[3].clone(),
                    license: Some(args[5].clone()),
                },
                "list" => {
                    return Err(invalid(
                        "invalid arguments for models list",
                        "qwark models list [--help]",
                    ));
                }
                "remove" => {
                    return Err(invalid(
                        "invalid arguments for models remove",
                        "qwark models remove <model-id>",
                    ));
                }
                "import" => {
                    return Err(invalid(
                        "invalid arguments for models import",
                        "qwark models import <file.gguf> <display-name> [--license <license>]",
                    ));
                }
                other => {
                    return Err(format!(
                        "unknown models command '{other}'. Run 'qwark models --help'."
                    ));
                }
            };
            Ok(CliCommand::Models(command))
        }
        Some("backup") => {
            let Some(subcommand) = args.get(1).map(String::as_str) else {
                return Ok(CliCommand::Backup(BackupCommand::Help));
            };
            if is_help(subcommand) {
                return if args.len() == 2 {
                    Ok(CliCommand::Backup(BackupCommand::Help))
                } else {
                    Err("backup help does not accept additional arguments".into())
                };
            }
            let command = match subcommand {
                "list" if args.len() == 2 => BackupCommand::List,
                "create" if args.len() == 2 => BackupCommand::Create,
                "verify" if args.len() == 3 => BackupCommand::Verify(args[2].clone()),
                "restore" if args.len() == 3 => BackupCommand::Restore(args[2].clone()),
                "export-encrypted" if args.len() == 4 => BackupCommand::ExportEncrypted {
                    backup_id: args[2].clone(),
                    destination: args[3].clone(),
                },
                "import-encrypted" if args.len() == 3 => BackupCommand::ImportEncrypted {
                    source: args[2].clone(),
                },
                "list" | "create" | "verify" | "restore" | "export-encrypted"
                | "import-encrypted" => {
                    return Err(invalid(
                        "invalid arguments for backup command",
                        "qwark backup <list|create|verify <backup-id>|restore <backup-id>|export-encrypted <backup-id> <file>|import-encrypted <file>",
                    ));
                }
                other => {
                    return Err(format!(
                        "unknown backup command '{other}'. Run 'qwark backup --help'."
                    ));
                }
            };
            Ok(CliCommand::Backup(command))
        }
        Some("components") => {
            let Some(subcommand) = args.get(1).map(String::as_str) else {
                return Ok(CliCommand::Components(ComponentsCommand::Help));
            };
            if is_help(subcommand) {
                return if args.len() == 2 {
                    Ok(CliCommand::Components(ComponentsCommand::Help))
                } else {
                    Err("components help does not accept additional arguments".into())
                };
            }

            let command = match subcommand {
                "list" if args.len() == 2 => ComponentsCommand::List,
                "list" if args.len() == 3 && is_help(&args[2]) => ComponentsCommand::Help,
                "install" if args.len() == 3 && is_help(&args[2]) => ComponentsCommand::Help,
                "install" if args.len() == 3 => ComponentsCommand::Install(args[2].clone()),
                "uninstall" if args.len() == 3 && is_help(&args[2]) => ComponentsCommand::Help,
                "uninstall" if args.len() == 3 => ComponentsCommand::Uninstall(args[2].clone()),
                "order" if args.len() == 2 => ComponentsCommand::Order,
                "order" if args.len() == 3 && is_help(&args[2]) => ComponentsCommand::Help,
                "list" => {
                    return Err(invalid(
                        "invalid arguments for components list",
                        "qwark components list [--help]",
                    ));
                }
                "install" => {
                    return Err(invalid(
                        "invalid arguments for components install",
                        "qwark components install <package-directory>",
                    ));
                }
                "uninstall" => {
                    return Err(invalid(
                        "invalid arguments for components uninstall",
                        "qwark components uninstall <component-id>",
                    ));
                }
                "order" => {
                    return Err(invalid(
                        "invalid arguments for components order",
                        "qwark components order",
                    ));
                }
                other => {
                    return Err(format!(
                        "unknown components command '{other}'. Run 'qwark components --help'."
                    ));
                }
            };
            Ok(CliCommand::Components(command))
        }
        Some(other) => Err(format!("unknown command '{other}'. Run 'qwark --help'.")),
    }
}

fn print_help() {
    println!(
        "Qwark

Usage:
  qwark                         Start the local core API
  qwark components <command>    Manage installed components
  qwark models <command>        Manage local GGUF models
  qwark backup <command>         Create, verify and restore local backups
  qwark --help                  Show this help
  qwark --version               Show the version

Model commands:
  models list
  models import <file.gguf> <display-name> [--license <license>]
  models remove <model-id>

Backup commands:
  backup list
  backup create
  backup verify <backup-id>
  backup restore <backup-id>   (stop Qwark first)

Component commands:
  components list
  components install <package-directory>
  components uninstall <component-id>
  components order

Component storage:
  Default: ./components (relative to the current working directory)
  Override: QWARK_COMPONENTS_DIR (must be an absolute path)

Runtime configuration:
  Default: ./qwark-runtime.json (missing file uses built-in executable discovery)
  Override: QWARK_RUNTIME_CONFIG (must be an absolute path)

The API listens on http://127.0.0.1:4317 by default. Override with QWARK_API_PORT."
    );
}

fn component_root_from(
    configured: Option<PathBuf>,
    current_directory: &Path,
) -> Result<PathBuf, io::Error> {
    let path = configured.unwrap_or_else(|| current_directory.join("components"));
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "QWARK_COMPONENTS_DIR must be an absolute path",
        ));
    }
    Ok(path)
}

fn component_root() -> Result<PathBuf, Box<dyn Error>> {
    let configured = env::var_os("QWARK_COMPONENTS_DIR").map(PathBuf::from);
    let current_directory = env::current_dir()?;
    Ok(component_root_from(configured, &current_directory)?)
}

fn runtime_config_path() -> Result<PathBuf, Box<dyn Error>> {
    let configured = env::var_os("QWARK_RUNTIME_CONFIG").map(PathBuf::from);
    let path = configured.unwrap_or(env::current_dir()?.join("qwark-runtime.json"));
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "QWARK_RUNTIME_CONFIG must be an absolute path",
        )
        .into());
    }
    Ok(path)
}

fn read_backup_passphrase() -> Result<String, Box<dyn Error>> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Err("encrypted backup passphrases must be supplied through stdin redirection; interactive terminal input is refused to prevent echoing the secret".into());
    }
    let mut password = String::new();
    stdin.lock().read_line(&mut password)?;
    while password.ends_with('\n') || password.ends_with('\r') {
        password.pop();
    }
    if !(12..=1024).contains(&password.len()) {
        return Err("backup passphrase must contain between 12 and 1024 bytes".into());
    }
    Ok(password)
}

fn run_backup(command: BackupCommand) -> Result<(), Box<dyn Error>> {
    if let BackupCommand::Help = &command {
        println!(
            "Usage:\n  qwark backup list\n  qwark backup create\n  qwark backup verify <backup-id>\n  qwark backup restore <backup-id>\n  qwark backup export-encrypted <backup-id> <file>\n  qwark backup import-encrypted <file>\n\nEncrypted import/export reads its passphrase from piped stdin (never from command-line arguments). Restore requires Qwark to be fully stopped first. Backups contain the SQLite database, models and logs."
        );
        return Ok(());
    }

    let paths = AppPaths::resolve()?;
    let manager = BackupManager::new(paths.clone());
    match command {
        BackupCommand::Help => unreachable!(),
        BackupCommand::List => {
            let backups = manager.list()?;
            if backups.is_empty() {
                println!("No backups found.");
            }
            for backup in backups {
                println!(
                    "{}  {} bytes  {} files",
                    backup.id, backup.size_bytes, backup.files
                );
            }
        }
        BackupCommand::Create => {
            let backup = manager.create()?;
            println!(
                "Created backup {} ({} bytes, {} files)",
                backup.id, backup.size_bytes, backup.files
            );
        }
        BackupCommand::Verify(id) => {
            let backup = manager.verify(&id)?;
            println!(
                "Backup {} passed integrity verification ({} files, {} bytes)",
                backup.id, backup.files, backup.size_bytes
            );
        }
        BackupCommand::Restore(id) => {
            manager.restore(&id)?;
            println!("Restored backup {id}. Start Qwark again.");
        }
        BackupCommand::ExportEncrypted {
            backup_id,
            destination,
        } => {
            let password = read_backup_passphrase()?;
            qwark_core::backup_archive::export_encrypted(
                &manager,
                &backup_id,
                Path::new(&destination),
                password.as_bytes(),
            )?;
            println!("Exported encrypted backup to {destination}.");
        }
        BackupCommand::ImportEncrypted { source } => {
            let password = read_backup_passphrase()?;
            let id = qwark_core::backup_archive::import_encrypted(
                &manager,
                Path::new(&source),
                password.as_bytes(),
            )?;
            println!(
                "Imported and verified backup {id}. Restore it with: qwark backup restore {id}"
            );
        }
    }
    Ok(())
}

fn run_models(command: ModelsCommand) -> Result<(), Box<dyn Error>> {
    match command {
        ModelsCommand::Help => println!(
            "Usage:
  qwark models list
  qwark models import <file.gguf> <display-name> [--license <license>]
  qwark models remove <model-id>

Model removal requires the Core server to be fully stopped first.
Run 'qwark --help' for global options."
        ),
        ModelsCommand::List => {
            let paths = AppPaths::resolve()?;
            let storage = AppStorage::open(&paths)?;
            let manager = ModelManager::new(paths, storage);
            let models = manager.list()?;
            if models.is_empty() {
                println!("No models imported.");
            }
            for model in models {
                println!(
                    "{}  {}  {:.2} GiB  {}",
                    model.id,
                    model.name,
                    model.size_bytes as f64 / 1_073_741_824.0,
                    model.sha256.as_deref().unwrap_or("hash unavailable")
                );
            }
        }
        ModelsCommand::Import {
            source,
            name,
            license,
        } => {
            let paths = AppPaths::resolve()?;
            let storage = AppStorage::open(&paths)?;
            let manager = ModelManager::new(paths, storage);
            let model = manager.import_gguf(Path::new(&source), &name, license.as_deref())?;
            println!(
                "Imported {} ({}) — {} bytes — SHA-256 {}",
                model.name,
                model.id,
                model.size_bytes,
                model.sha256.as_deref().unwrap_or("unavailable")
            );
        }
        ModelsCommand::Remove(id) => {
            let paths = AppPaths::resolve()?;
            let storage = AppStorage::open(&paths)?;
            let manager = ModelManager::new(paths, storage);
            manager.remove(&id)?;
            println!("Removed model {id}");
        }
    }
    Ok(())
}

fn run_components(command: ComponentsCommand) -> Result<(), Box<dyn Error>> {
    match command {
        ComponentsCommand::Help => {
            println!(
                "Usage:
  qwark components list
  qwark components install <package-directory>
  qwark components uninstall <component-id>
  qwark components order"
            );
        }
        ComponentsCommand::List => {
            let manager = ComponentManager::new(component_root()?);
            let components = manager.list()?;
            if components.is_empty() {
                println!("No components installed.");
            } else {
                for (id, component) in components {
                    println!(
                        "{id} {} ({:?})",
                        component.manifest.version, component.manifest.kind
                    );
                }
            }
        }
        ComponentsCommand::Install(source) => {
            let manager = ComponentManager::new(component_root()?);
            let installed = manager.install(Path::new(&source))?;
            println!(
                "Installed {} {} into {}",
                installed.manifest.id,
                installed.manifest.version,
                installed.directory.display()
            );
        }
        ComponentsCommand::Uninstall(id) => {
            let root = component_root()?;
            let data_directory = root
                .parent()
                .ok_or_else(|| io::Error::other("component directory has no parent"))?;
            let permissions = PermissionStore::open(data_directory.join("permissions.json"))?;
            let manager = ComponentManager::new(root);
            manager.uninstall_with_permission_store(&id, &permissions)?;
            println!("Uninstalled {id} and revoked its stored permissions");
        }
        ComponentsCommand::Order => {
            let manager = ComponentManager::new(component_root()?);
            for id in manager.installation_order()? {
                println!("{id}");
            }
        }
    }

    Ok(())
}

async fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_args(&args).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))? {
        CliCommand::Help => print_help(),
        CliCommand::Version => println!("qwark {}", env!("CARGO_PKG_VERSION")),
        CliCommand::Components(command) => run_components(command)?,
        CliCommand::Models(command) => run_models(command)?,
        CliCommand::Backup(command) => run_backup(command)?,
        CliCommand::Serve => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .init();

            let mut registry = Registry::default();
            registry.register(qwark_core::manifest::inference_component_manifest())?;
            let components_directory = component_root()?;
            let issues = registry.load_directory(&components_directory)?;
            for issue in issues {
                tracing::warn!(
                    path = %issue.path.display(),
                    error = %issue.message,
                    "Component manifest skipped"
                );
            }
            tracing::info!(count = registry.len(), path = %components_directory.display(), "Component registry loaded");

            let data_directory = components_directory
                .parent()
                .ok_or_else(|| io::Error::other("component directory has no parent"))?;
            std::fs::create_dir_all(data_directory)?;
            let permissions = Arc::new(PermissionStore::open(
                data_directory.join("permissions.json"),
            )?);
            permissions.reconcile_components(&registry.list())?;
            tracing::info!(
                "Persistent component permissions reconciled with the installed catalogue"
            );

            let app_paths = AppPaths::resolve()?;
            let _process_lock = AppProcessLock::acquire(&app_paths.root)?;
            let app_storage = AppStorage::open(&app_paths)?;
            tracing::info!(
                database = %app_paths.database.display(),
                models = %app_paths.models.display(),
                "Persistent local AI application storage initialized"
            );

            let runtime_path = runtime_config_path()?;
            let runtime_config = RuntimeConfig::load(&runtime_path)?;
            tracing::info!(path = %runtime_path.display(), "Runtime configuration loaded");

            let local_auth = Arc::new(qwark_core::local_auth::LocalAuth::open(
                &app_paths.database,
            )?);
            if let Some(token) = local_auth.bootstrap_token_for_terminal()? {
                println!(
                    "\nQwark first-run setup token (enter it in the browser; do not share it):\n{token}\n"
                );
            }
            tracing::info!(
                "Local account authentication initialized; first-run setup is available in the browser"
            );

            let port = env::var("QWARK_API_PORT")
                .ok()
                .map(|value| value.parse::<u16>())
                .transpose()?
                .unwrap_or(4317);
            if port == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "QWARK_API_PORT must be between 1 and 65535",
                )
                .into());
            }
            let address = SocketAddr::from(([127, 0, 0, 1], port));
            let listener = tokio::net::TcpListener::bind(address).await?;
            tracing::info!(%address, "Qwark core listening");

            axum::serve(
                listener,
                api::router_with_storage(
                    registry,
                    runtime_config,
                    components_directory,
                    permissions,
                    app_storage,
                    app_paths,
                    local_auth,
                )
                .await
                .map_err(io::Error::other)?,
            )
            .await?;
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("qwark: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn component_root_uses_working_directory_and_requires_absolute_override() {
        let cwd = std::env::temp_dir().join("qwark-cli-test");
        let expected_default = cwd.join("components");
        let override_path = std::env::temp_dir().join("qwark-cli-override/components");
        assert_eq!(component_root_from(None, &cwd).unwrap(), expected_default);
        assert_eq!(
            component_root_from(Some(override_path.clone()), &cwd).unwrap(),
            override_path
        );
        assert!(component_root_from(Some(PathBuf::from("relative/components")), &cwd).is_err());
    }

    #[test]
    fn runtime_config_path_requires_absolute_override() {
        assert!(runtime_config_path().is_ok());
        let cwd = std::env::current_dir().unwrap();
        assert!(cwd.join("qwark-runtime.json").is_absolute());
    }

    #[test]
    fn no_arguments_starts_the_server() {
        assert!(matches!(parse_args(&args(&[])), Ok(CliCommand::Serve)));
    }

    #[test]
    fn parses_backup_commands_and_rejects_extra_arguments() {
        assert!(matches!(
            parse_args(&args(&["backup", "list"])),
            Ok(CliCommand::Backup(BackupCommand::List))
        ));
        assert!(matches!(
            parse_args(&args(&["backup", "create"])),
            Ok(CliCommand::Backup(BackupCommand::Create))
        ));
        assert!(matches!(
            parse_args(&args(&["backup", "verify", "backup-123-abcd"])),
            Ok(CliCommand::Backup(BackupCommand::Verify(_)))
        ));
        assert!(matches!(
            parse_args(&args(&["backup", "restore", "backup-123-abcd"])),
            Ok(CliCommand::Backup(BackupCommand::Restore(_)))
        ));
        assert!(matches!(
            parse_args(&args(&["backup", "--help"])),
            Ok(CliCommand::Backup(BackupCommand::Help))
        ));
        assert!(parse_args(&args(&["backup", "create", "extra"])).is_err());
        assert!(parse_args(&args(&["backup", "verify"])).is_err());
    }

    #[test]
    fn parses_component_commands() {
        assert!(matches!(
            parse_args(&args(&["components", "list"])),
            Ok(CliCommand::Components(ComponentsCommand::List))
        ));
        assert!(matches!(
            parse_args(&args(&["components", "install", "./my-plugin"])),
            Ok(CliCommand::Components(ComponentsCommand::Install(_)))
        ));
        assert!(matches!(
            parse_args(&args(&["components", "uninstall", "my-plugin"])),
            Ok(CliCommand::Components(ComponentsCommand::Uninstall(_)))
        ));
        assert!(matches!(
            parse_args(&args(&["components", "order"])),
            Ok(CliCommand::Components(ComponentsCommand::Order))
        ));
    }

    #[test]
    fn parses_model_commands() {
        assert!(matches!(
            parse_args(&args(&["models", "list"])),
            Ok(CliCommand::Models(ModelsCommand::List))
        ));
        assert!(matches!(
            parse_args(&args(&["models", "import", "model.gguf", "My model"])),
            Ok(CliCommand::Models(ModelsCommand::Import {
                license: None,
                ..
            }))
        ));
        assert!(matches!(
            parse_args(&args(&[
                "models",
                "import",
                "model.gguf",
                "My model",
                "--license",
                "MIT"
            ])),
            Ok(CliCommand::Models(ModelsCommand::Import {
                license: Some(_),
                ..
            }))
        ));
        assert!(matches!(
            parse_args(&args(&["models", "remove", "model-id"])),
            Ok(CliCommand::Models(ModelsCommand::Remove(_)))
        ));
        assert!(parse_args(&args(&["models", "import", "model.gguf"])).is_err());
    }

    #[test]
    fn rejects_unknown_commands_and_extra_arguments() {
        assert!(parse_args(&args(&["componets", "list"])).is_err());
        assert!(parse_args(&args(&["components", "list", "unexpected"])).is_err());
        assert!(parse_args(&args(&["components", "install"])).is_err());
    }

    #[test]
    fn model_subcommands_have_consistent_help_and_usage_errors() {
        for values in [
            &["models", "--help"][..],
            &["models", "list", "--help"][..],
            &["models", "import", "--help"][..],
            &["models", "remove", "-h"][..],
        ] {
            assert!(matches!(
                parse_args(&args(values)),
                Ok(CliCommand::Models(ModelsCommand::Help))
            ));
        }

        let missing_import_name = parse_args(&args(&["models", "import", "model.gguf"]))
            .err()
            .expect("missing import name must be rejected");
        assert!(missing_import_name.contains("qwark models import <file.gguf> <display-name>"));

        let extra_list_argument = parse_args(&args(&["models", "list", "extra"]))
            .err()
            .expect("extra list argument must be rejected");
        assert!(extra_list_argument.contains("qwark models list [--help]"));

        assert!(parse_args(&args(&["models", "unknown"])).is_err());
    }

    #[test]
    fn component_subcommands_reject_extra_arguments_and_accept_help() {
        for values in [
            &["components", "list", "-h"][..],
            &["components", "install", "--help"][..],
            &["components", "uninstall", "help"][..],
            &["components", "order", "--help"][..],
        ] {
            assert!(matches!(
                parse_args(&args(values)),
                Ok(CliCommand::Components(ComponentsCommand::Help))
            ));
        }

        assert!(parse_args(&args(&["components", "install", "package", "extra"])).is_err());
        assert!(parse_args(&args(&["components", "order", "extra"])).is_err());
        assert!(parse_args(&args(&["components", "help", "extra"])).is_err());
    }

    #[test]
    fn global_help_rejects_trailing_arguments() {
        assert!(parse_args(&args(&["--help", "extra"])).is_err());
        assert!(parse_args(&args(&["help", "extra"])).is_err());
    }

    #[test]
    fn supports_help_and_version() {
        assert!(matches!(
            parse_args(&args(&["--help"])),
            Ok(CliCommand::Help)
        ));
        assert!(matches!(
            parse_args(&args(&["components"])),
            Ok(CliCommand::Components(ComponentsCommand::Help))
        ));
        assert!(matches!(
            parse_args(&args(&["components", "--help"])),
            Ok(CliCommand::Components(ComponentsCommand::Help))
        ));
        assert!(parse_args(&args(&["components", "--help", "extra"])).is_err());
        assert!(matches!(
            parse_args(&args(&["components", "install", "--help"])),
            Ok(CliCommand::Components(ComponentsCommand::Help))
        ));
        assert!(matches!(
            parse_args(&args(&["components", "uninstall", "-h"])),
            Ok(CliCommand::Components(ComponentsCommand::Help))
        ));
        assert!(matches!(
            parse_args(&args(&["components", "list", "--help"])),
            Ok(CliCommand::Components(ComponentsCommand::Help))
        ));
        assert!(matches!(
            parse_args(&args(&["components", "order", "-h"])),
            Ok(CliCommand::Components(ComponentsCommand::Help))
        ));
        assert!(parse_args(&args(&["--version", "extra"])).is_err());
        assert!(matches!(
            parse_args(&args(&["--version"])),
            Ok(CliCommand::Version)
        ));
    }
}
