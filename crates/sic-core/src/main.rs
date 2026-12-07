use std::{error::Error, net::SocketAddr, path::Path};

use sic_core::{api, registry::Registry};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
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
