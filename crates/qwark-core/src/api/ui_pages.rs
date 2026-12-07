use super::ApiState;

use axum::{
    Router,
    extract::Path,
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
};

pub fn router() -> Router<ApiState> {
    Router::<ApiState>::new()
        .route("/dashboard", get(dashboard))
        .route("/signin", get(signin))
        .route("/settings", get(settings))
        .route("/library", get(library))
        .route("/skills", get(skills))
        .route("/tools", get(tools))
        .route("/health", get(health_page))
        .route("/pages-assets/{*path}", get(asset))
}

fn render(name: &str, title: &str, fragment: &str, stylesheet: &str) -> Html<String> {
    Html(
        include_str!("../../../../ui/index.html")
            .replace("{{PAGE_TITLE}}", title)
            .replace("{{PAGE}}", name)
            .replace("{{CONVERSATION_ID}}", "")
            .replace("{{PAGE_CONTENT}}", fragment)
            .replace("{{PAGE_STYLESHEET}}", stylesheet),
    )
}

async fn dashboard() -> Html<String> {
    render(
        "dashboard",
        "Dashboard",
        include_str!("../../../../ui/pages/dashboard.html"),
        "/pages-assets/css/dashboard.css",
    )
}

async fn settings() -> Html<String> {
    render(
        "settings",
        "Settings",
        include_str!("../../../../ui/pages/settings.html"),
        "/pages-assets/css/settings.css",
    )
}

async fn library() -> Html<String> {
    render(
        "library",
        "Library",
        include_str!("../../../../ui/pages/library.html"),
        "/pages-assets/css/library.css",
    )
}

async fn skills() -> Html<String> {
    render(
        "skills",
        "Skills",
        include_str!("../../../../ui/pages/skills.html"),
        "/pages-assets/css/skills.css",
    )
}

async fn tools() -> Html<String> {
    render(
        "tools",
        "Tools",
        include_str!("../../../../ui/pages/tools.html"),
        "/pages-assets/css/tools.css",
    )
}

async fn health_page() -> Html<String> {
    render(
        "status",
        "Qwark Health",
        include_str!("../../../../ui/pages/status.html"),
        "/assets/css/status.css",
    )
}

async fn signin() -> Html<&'static str> {
    Html(include_str!("../../../../ui/signin/index.html"))
}

async fn asset(Path(path): Path<String>) -> Response {
    let (content_type, body) = match path.as_str() {
        "css/dashboard.css" => (
            "text/css; charset=utf-8",
            include_str!("../../../../ui/pages/dashboard.css"),
        ),
        "css/settings.css" => (
            "text/css; charset=utf-8",
            include_str!("../../../../ui/pages/settings.css"),
        ),
        "css/library.css" => (
            "text/css; charset=utf-8",
            include_str!("../../../../ui/pages/library.css"),
        ),
        "css/skills.css" => (
            "text/css; charset=utf-8",
            include_str!("../../../../ui/pages/skills.css"),
        ),
        "css/tools.css" => (
            "text/css; charset=utf-8",
            include_str!("../../../../ui/pages/tools.css"),
        ),
        "css/signin.css" => (
            "text/css; charset=utf-8",
            include_str!("../../../../ui/signin/signin.css"),
        ),
        "js/pages/dashboard.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../../../../ui/js/pages/dashboard.js"),
        ),
        "js/pages/settings.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../../../../ui/js/pages/settings.js"),
        ),
        "js/pages/library.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../../../../ui/js/pages/library.js"),
        ),
        "js/pages/skills.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../../../../ui/js/pages/skills.js"),
        ),
        "js/pages/tools.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../../../../ui/js/pages/tools.js"),
        ),
        "js/signin.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../../../../ui/signin/signin.js"),
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}
