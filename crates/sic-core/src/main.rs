use std::{env, error::Error, net::SocketAddr, path::Path};

use sic_core::{api, manager::ComponentManager, registry::Registry};

fn component_manager() -> ComponentManager {
    ComponentManager::new("./components")
}

fn run_component_command(args: &[String]) -> Result<bool, Box<dyn Error>> {
    if args.first().map(String::as_str) != Some("components") {
        return Ok(false);
    }

    let manager = component_manager();
    match args.get(1).map(String::as_str) {
        Some("list") => {
            for (id, component) in manager.list()? {
                println!(
                    "{} {} ({:?})",
                    id, component.manifest.version, component.manifest.kind
                );
            }
        }
        Some("install") => {
            let source = args
                .get(2)
                .ok_or("usage: sic-core components install <package-directory>")?;
            let installed = manager.install(Path::new(source))?;
            println!(
                "Installed {} {} into {}",
                installed.manifest.id,
                installed.manifest.version,
                installed.directory.display()
            );
        }
        Some("uninstall") => {
            let id = args
                .get(2)
                .ok_or("usage: sic-core components uninstall <component-id>")?;
            manager.uninstall(id)?;
            println!("Uninstalled {id}");
        }
        Some("order") => {
            for id in manager.installation_order()? {
                println!("{id}");
            }
        }
        _ => {
            eprintln!("Usage:");
            eprintln!("  sic-core components list");
            eprintln!("  sic-core components install <package-directory>");
            eprintln!("  sic-core components uninstall <component-id>");
            eprintln!("  sic-core components order");
        }
    }

    Ok(true)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    if run_component_command(&args)? {
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let mut registry = Registry::default();
    let issues = registry.load_directory(Path::new("./components"))?;
    for issue in issues {
        tracing::warn!(path = %issue.path.display(), error = %issue.message, "Component manifest skipped");
    }
    tracing::info!(count = registry.len(), "Component registry loaded");

    // The first development version binds to loopback only.
    let address = SocketAddr::from(([127, 0, 0, 1], 4317));
    let listener = tokio::net::TcpListener::bind(address).await?;
    tracing::info!(%address, "Software IA Container core listening");

    axum::serve(listener, api::router(registry)).await?;
    Ok(())
}
