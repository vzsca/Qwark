# Qwark workspace UI

Qwark Core serves a multi-page local web application. Each URL is a separate HTML document navigation; the shared shell and navigation are reused, while page markup, styles and JavaScript modules remain separate.

| Route | Page |
|---|---|
| `/signin` | Sign in / first-run account setup |
| `/dashboard` | Workspace dashboard |
| `/` and `/chat/<uuid>` | New or existing conversation |
| `/models` | Local model management |
| `/library` | Per-user document library (import, search, delete) |
| `/skills` | Installed skills |
| `/tools` | Installed tools |
| `/health` | Core and host health |
| `/settings` | Security, backups, and (owner only) users and plugins |

Shared layout is in `index.html`; authentication has its own document under `signin/`. Each page has its own fragment, stylesheet and module. Some pages are UI workspaces whose backend functionality is not implemented yet.

New page assets are served from `/pages-assets/` by `api/ui_pages.rs`; existing page assets remain embedded by `api.rs`.
